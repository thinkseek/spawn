//! Cross-host D6 CAS incremental sync and durable workspace checkpoint
//! wire protocol (`POST /node/v1/cas/have`, `GET|PUT /node/v1/cas/objects/...`,
//! `POST /node/v1/jobs/<job_id>/checkpoint`).

use std::fmt;

use serde::{Deserialize, Serialize};

use super::codec::{MAX_SAFE, is_lower_hex, parse_decimal};
use super::json;
use super::target::{PATH_PREFIX, is_job_id};
use super::{Error, Limit, VERSION};

/// Hard single-object and chunk cap (4 MiB), matching `spawn_cas::CHUNK_MAX`.
pub const CAS_MAX_OBJECT_BYTES: usize = 4 * 1024 * 1024;
/// Maximum digests accepted per `/node/v1/cas/have` request batch.
pub const CAS_HAVE_MAX_DIGESTS: usize = 4_096;
/// Maximum byte length allowed for token metadata (`source_event_id`, `idempotency_key`, `native_session_id`).
pub const MAX_OPTIONAL_TEXT: usize = 256;
/// Maximum byte length allowed for optional checkpoint `summary`.
pub const MAX_SUMMARY_TEXT: usize = 1_024;
/// Cumulative staged upload bytes permitted per active leased job (256 MiB).
pub const CAS_JOB_MAX_STAGED_BYTES: u64 = 256 * 1024 * 1024;
/// Cumulative staged upload bytes permitted across the gateway (4 GiB).
pub const CAS_GLOBAL_MAX_STAGED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Idle lifetime of per-job staging accounting: an entry untouched for this
/// long is evicted before the next budget check, so a job whose sync died
/// (failed checkpoint, lost lease, crashed node) cannot hold its cap forever.
pub const CAS_STAGING_TTL_MS: u64 = 10 * 60 * 1000;

/// Static path for `POST /node/v1/cas/have`.
pub const CAS_HAVE_PATH: &str = "/node/v1/cas/have";

/// Validates that `text` is a canonical `sha256:<64 lowercase hex>` digest.
pub fn check_sha256_digest(text: &str) -> Result<(), Error> {
    let Some(hex) = text.strip_prefix("sha256:") else {
        return Err(Error::Digest);
    };
    if is_lower_hex(hex, 64) {
        Ok(())
    } else {
        Err(Error::Digest)
    }
}

/// Validates printable identifier/cursor token (`1..=256` bytes, trimmed,
/// no Unicode control characters). The control test is on `char` (Unicode
/// `Cc`, exactly Go's `unicode.IsControl`): a byte-only check would miss the
/// C1 controls U+0080..=U+009F encoded as two UTF-8 bytes.
fn check_token(label: &'static str, text: &str) -> Result<(), Error> {
    if text.is_empty()
        || text.len() > MAX_OPTIONAL_TEXT
        || text.trim() != text
        || text.chars().any(char::is_control)
    {
        return Err(Error::Body(label));
    }
    Ok(())
}

/// Validates optional `summary` text (`1..=1_024` bytes, no Unicode control
/// chars other than `\n`/`\t`; C1 controls U+0080..=U+009F are rejected).
fn check_optional_summary(summary: Option<&str>) -> Result<(), Error> {
    let Some(text) = summary else {
        return Ok(());
    };
    if text.is_empty()
        || text.len() > MAX_SUMMARY_TEXT
        || text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(Error::Body("checkpoint invalid summary"));
    }
    Ok(())
}

/// Builds `/node/v1/cas/objects/<digest>?job_id=<id>&lease_epoch=<n>&kind=<kind>`.
pub fn cas_object_path(
    digest: &str,
    job_id: &str,
    lease_epoch: u64,
    kind: CasObjectKind,
) -> String {
    format!(
        "{PATH_PREFIX}cas/objects/{digest}?job_id={job_id}&lease_epoch={lease_epoch}&kind={}",
        kind.as_str()
    )
}

/// Builds `/node/v1/jobs/<job_id>/checkpoint`.
pub fn checkpoint_path(job_id: &str) -> String {
    format!("{PATH_PREFIX}jobs/{job_id}/checkpoint")
}

/// Logical CAS payload kind carried by `/node/v1/cas/objects/<digest>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CasObjectKind {
    /// Whole unchunked file blob (`objects/sha256/`).
    Blob,
    /// Single FastCDC v1 chunk (`objects/sha256/`).
    Chunk,
    /// Canonical `spawn-tree-v1` directory tree (`objects/sha256/`).
    Tree,
    /// Canonical `spawn-snapshot-v1` checkpoint root (`objects/sha256/`).
    Snapshot,
    /// Canonical `spawn-commit-v2` commit object (`objects/sha256/`).
    Commit,
    /// Canonical `spawn-chunks-v1` multi-chunk file index (`chunk-index/sha256/`).
    ChunkIndex,
}

impl CasObjectKind {
    /// Parses the wire snake-case kind string.
    pub fn parse(text: &str) -> Result<Self, Error> {
        match text {
            "blob" => Ok(Self::Blob),
            "chunk" => Ok(Self::Chunk),
            "tree" => Ok(Self::Tree),
            "snapshot" => Ok(Self::Snapshot),
            "commit" => Ok(Self::Commit),
            "chunk_index" => Ok(Self::ChunkIndex),
            _ => Err(Error::Target),
        }
    }

    /// Returns the canonical wire string for this object kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Chunk => "chunk",
            Self::Tree => "tree",
            Self::Snapshot => "snapshot",
            Self::Commit => "commit",
            Self::ChunkIndex => "chunk_index",
        }
    }
}

impl fmt::Display for CasObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated query parameters binding a CAS object GET or PUT to a leased job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasObjectQuery {
    /// Job identifier holding or previously holding the lease.
    pub job_id: String,
    /// Monotonic lease epoch (`>= 1`).
    pub lease_epoch: u64,
    /// Explicit CAS payload kind (`Some` required for `PUT`, optional on `GET`).
    pub kind: Option<CasObjectKind>,
}

impl CasObjectQuery {
    /// Parses and strictly validates `?job_id=...&lease_epoch=...[&kind=...]`.
    pub fn parse(query: Option<&str>, require_kind: bool) -> Result<Self, Error> {
        let raw = query.filter(|q| !q.is_empty()).ok_or(Error::Target)?;
        let mut job_id: Option<String> = None;
        let mut lease_epoch: Option<u64> = None;
        let mut kind: Option<CasObjectKind> = None;

        for pair in raw.split('&') {
            let (key, val) = pair.split_once('=').ok_or(Error::Target)?;
            match key {
                "job_id" => {
                    if job_id.is_some() || !is_job_id(val) {
                        return Err(Error::Target);
                    }
                    job_id = Some(val.to_string());
                }
                "lease_epoch" => {
                    if lease_epoch.is_some() {
                        return Err(Error::Target);
                    }
                    let parsed = parse_decimal(val).map_err(|_| Error::Target)?;
                    if parsed == 0 {
                        return Err(Error::Target);
                    }
                    lease_epoch = Some(parsed);
                }
                "kind" => {
                    if kind.is_some() {
                        return Err(Error::Target);
                    }
                    kind = Some(CasObjectKind::parse(val)?);
                }
                _ => return Err(Error::Target),
            }
        }

        let job_id = job_id.ok_or(Error::Target)?;
        let lease_epoch = lease_epoch.ok_or(Error::Target)?;
        if require_kind && kind.is_none() {
            return Err(Error::Target);
        }
        Ok(Self {
            job_id,
            lease_epoch,
            kind,
        })
    }

    /// Parses the strict `GET /node/v1/cas/objects/<digest>` query grammar,
    /// byte-parity with the frozen Go client's `validateCASObjectQuery` GET
    /// arm (`proto/cas_sync.go`): exactly two parameters (`job_id`,
    /// `lease_epoch`) joined by exactly one `&`, and never a `kind` (the Go
    /// `CASObjectTarget` omits kind for GET; the gateway serves both whole
    /// objects and chunk indexes through the kind-less fallback read).
    ///
    /// Key order is not pinned (Go's `url.ParseQuery` is a map), so
    /// `lease_epoch=…&job_id=…` is accepted exactly as `job_id=…&lease_epoch=…`.
    pub fn parse_get(query: Option<&str>) -> Result<Self, Error> {
        let parsed = Self::parse(query, false)?;
        if parsed.kind.is_some() {
            return Err(Error::Target);
        }
        // `split('&')` yields `count('&') + 1` pairs; the generic parser has
        // already rejected duplicates/unknown/empty pairs, so pin the literal
        // separator count to the Go `strings.Count(query, "&") == 1` rule.
        if query.is_some_and(|raw| raw.matches('&').count() != 1) {
            return Err(Error::Target);
        }
        Ok(parsed)
    }
}

/// Request body for `POST /node/v1/cas/have`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasHaveRequest {
    /// Optional protocol version (must equal [`VERSION`] when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u64>,
    /// Job identifier requesting deduplicated CAS transfer.
    pub job_id: String,
    /// Current lease epoch for `job_id`.
    pub lease_epoch: u64,
    /// Candidate CAS object/chunk/tree/snapshot/commit/chunk-index digests.
    #[serde(default)]
    pub digests: Vec<String>,
}

impl CasHaveRequest {
    /// Parses strict JSON within [`Limit::CasHave`] and validates all fields.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::CasHave.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::CasHave,
                size: bytes.len(),
            });
        }
        let parsed: Self = json::parse(bytes)?;
        parsed.validate()?;
        Ok(parsed)
    }

    /// Validates all semantic invariants on an already-parsed request.
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(v) = self.v
            && v != VERSION
        {
            return Err(Error::Body("cas_have version mismatch"));
        }
        if !is_job_id(&self.job_id) {
            return Err(Error::Body("cas_have invalid job_id"));
        }
        if self.lease_epoch == 0 || self.lease_epoch >= MAX_SAFE {
            return Err(Error::Body("cas_have invalid lease_epoch"));
        }
        if self.digests.len() > CAS_HAVE_MAX_DIGESTS {
            return Err(Error::Body("cas_have batch exceeds 4096 digests"));
        }
        for digest in &self.digests {
            check_sha256_digest(digest)?;
        }
        Ok(())
    }
}

/// Response body for `POST /node/v1/cas/have`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasHaveResponse {
    /// Protocol version ([`VERSION`]).
    pub v: u64,
    /// Subset of `digests` already stored in primary CAS (`objects/` or `chunk-index/`).
    pub have: Vec<String>,
    /// Subset of `digests` absent from primary CAS.
    pub missing: Vec<String>,
    /// Gateway Unix millisecond response timestamp.
    pub server_time_ms: u64,
}

impl CasHaveResponse {
    /// Parses strict JSON response and validates digests.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::CasHave.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::CasHave,
                size: bytes.len(),
            });
        }
        let parsed: Self = json::parse(bytes)?;
        if parsed.v != VERSION {
            return Err(Error::Body("cas_have response version mismatch"));
        }
        let total = parsed
            .have
            .len()
            .checked_add(parsed.missing.len())
            .ok_or(Error::Body("cas_have response overflow"))?;
        if total > CAS_HAVE_MAX_DIGESTS {
            return Err(Error::Body("cas_have response exceeds 4096 digests"));
        }
        for digest in parsed.have.iter().chain(&parsed.missing) {
            check_sha256_digest(digest)?;
        }
        Ok(parsed)
    }
}

/// Signed JSON response body returned on `PUT /node/v1/cas/objects/<digest>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasObjectPutResponse {
    /// Protocol version ([`VERSION`]).
    pub v: u64,
    /// Content digest stored (`sha256:<64 lowercase hex>`).
    pub digest: String,
    /// True if newly stored on this request; false if already present (deduplicated).
    pub stored: bool,
    /// Exact byte length verified and stored.
    pub bytes: u64,
    /// Gateway Unix millisecond timestamp.
    pub server_time_ms: u64,
}

impl CasObjectPutResponse {
    /// Parses and validates a PUT response.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let parsed: Self = json::parse(bytes)?;
        if parsed.v != VERSION {
            return Err(Error::Body("cas_object put version mismatch"));
        }
        check_sha256_digest(&parsed.digest)?;
        Ok(parsed)
    }
}

/// Why a node emitted a durable workspace checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointReason {
    /// Background interval sync during an active turn.
    Periodic,
    /// Cooperative drain checkpoint before shutting down or yielding the host.
    PreDrain,
    /// Preemption notice before forced termination.
    Preempt,
    /// End-of-turn quiescent workspace capture.
    TurnEnd,
    /// Final checkpoint immediately prior to terminal result submission.
    Final,
    /// Explicit or test-triggered checkpoint.
    Manual,
}

impl CheckpointReason {
    /// Canonical wire string matching SQL check constraints.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Periodic => "periodic",
            Self::PreDrain => "pre_drain",
            Self::Preempt => "preempt",
            Self::TurnEnd => "turn_end",
            Self::Final => "final",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for CheckpointReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Request body for `POST /node/v1/jobs/<job_id>/checkpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRequest {
    /// Optional protocol version (must equal [`VERSION`] when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u64>,
    /// Optional job identifier (must match URL `<job_id>` when present).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Current monotonic lease epoch held by the node (`>= 1`).
    pub lease_epoch: u64,
    /// Strictly increasing per-epoch checkpoint turn sequence (`>= 1`).
    pub turn_seq: u64,
    /// Optional prior checkpoint snapshot digest for incremental lineage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_snapshot: Option<String>,
    /// Root `spawn-snapshot-v1` digest previously uploaded to CAS.
    pub snapshot: String,
    /// Origin node event identifier associated with this checkpoint.
    pub source_event_id: String,
    /// Per-job deduplication key making retries safe.
    pub idempotency_key: String,
    /// Optional CAS blob digest carrying serialized recovery context bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_bundle_digest: Option<String>,
    /// Optional CAS blob digest carrying redacted transcript tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_tail_digest: Option<String>,
    /// Optional engine-native session identifier for same-host resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// Optional short human-readable progress summary (`<= 1_024` bytes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional delta bytes transferred to produce this checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_bytes: Option<u64>,
    /// Optional lifecycle trigger (defaults to `turn_end` in ledger).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<CheckpointReason>,
}

impl CheckpointRequest {
    /// Parses strict JSON within [`Limit::Checkpoint`] and validates against `path_job_id`.
    pub fn parse_for_job(bytes: &[u8], path_job_id: &str) -> Result<Self, Error> {
        if bytes.len() > Limit::Checkpoint.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::Checkpoint,
                size: bytes.len(),
            });
        }
        let parsed: Self = json::parse(bytes)?;
        parsed.validate_for_job(path_job_id)?;
        Ok(parsed)
    }

    /// Validates all semantic invariants against `path_job_id`.
    pub fn validate_for_job(&self, path_job_id: &str) -> Result<(), Error> {
        if let Some(v) = self.v
            && v != VERSION
        {
            return Err(Error::Body("checkpoint version mismatch"));
        }
        if !is_job_id(path_job_id) {
            return Err(Error::Body("checkpoint invalid path job_id"));
        }
        if let Some(job_id) = self.job_id.as_deref()
            && (!is_job_id(job_id) || job_id != path_job_id)
        {
            return Err(Error::Body("checkpoint job_id mismatch"));
        }
        if self.lease_epoch == 0 || self.lease_epoch >= MAX_SAFE {
            return Err(Error::Body("checkpoint invalid lease_epoch"));
        }
        if self.turn_seq == 0 || self.turn_seq >= MAX_SAFE {
            return Err(Error::Body("checkpoint invalid turn_seq"));
        }
        if let Some(parent) = self.parent_snapshot.as_deref() {
            check_sha256_digest(parent)?;
        }
        check_sha256_digest(&self.snapshot)?;
        check_token("checkpoint invalid source_event_id", &self.source_event_id)?;
        check_token("checkpoint invalid idempotency_key", &self.idempotency_key)?;
        if let Some(bundle) = self.context_bundle_digest.as_deref() {
            check_sha256_digest(bundle)?;
        }
        if let Some(tail) = self.transcript_tail_digest.as_deref() {
            check_sha256_digest(tail)?;
        }
        if let Some(native) = self.native_session_id.as_deref() {
            check_token("checkpoint invalid native_session_id", native)?;
        }
        check_optional_summary(self.summary.as_deref())?;
        if let Some(delta) = self.delta_bytes
            && delta >= MAX_SAFE
        {
            return Err(Error::Body("checkpoint invalid delta_bytes"));
        }
        Ok(())
    }
}

/// Response body returned when `POST /node/v1/jobs/<job_id>/checkpoint` succeeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointResponse {
    /// Protocol version ([`VERSION`]).
    pub v: u64,
    /// Job identifier that owns this checkpoint.
    pub job_id: String,
    /// Lease epoch recorded for the checkpoint.
    pub lease_epoch: u64,
    /// Turn sequence recorded in `spawn_remote_checkpoints`.
    pub turn_seq: u64,
    /// Durable `spawn-snapshot-v1` root digest.
    pub snapshot: String,
    /// Durable `spawn-tree-v1` root digest resolved from `snapshot`.
    pub tree_digest: String,
    /// Gateway Unix millisecond timestamp recorded on `spawn_remote_checkpoints`.
    pub recorded_at_ms: u64,
    /// True if an identical earlier `idempotency_key` produced the stored row.
    pub dedup: bool,
    /// Gateway Unix millisecond response timestamp.
    pub server_time_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex64(byte: u8) -> String {
        format!("sha256:{}", format!("{byte:02x}").repeat(32))
    }

    #[test]
    fn cas_object_query_enforces_required_params_and_rejects_duplicates() {
        let q = CasObjectQuery::parse(Some("job_id=agent-1&lease_epoch=3&kind=chunk_index"), true)
            .expect("valid query");
        assert_eq!(q.job_id, "agent-1");
        assert_eq!(q.lease_epoch, 3);
        assert_eq!(q.kind, Some(CasObjectKind::ChunkIndex));

        let get_no_kind =
            CasObjectQuery::parse(Some("job_id=agent-1&lease_epoch=1"), false).expect("get ok");
        assert_eq!(get_no_kind.kind, None);

        assert_eq!(
            CasObjectQuery::parse(Some("job_id=agent-1&lease_epoch=1"), true),
            Err(Error::Target)
        );
        assert_eq!(
            CasObjectQuery::parse(Some("job_id=agent-1&lease_epoch=0&kind=blob"), true),
            Err(Error::Target)
        );
        assert_eq!(
            CasObjectQuery::parse(
                Some("job_id=agent-1&job_id=agent-2&lease_epoch=1&kind=blob"),
                true
            ),
            Err(Error::Target)
        );
        assert_eq!(
            CasObjectQuery::parse(
                Some("job_id=agent-1&lease_epoch=1&extra=foo&kind=blob"),
                true
            ),
            Err(Error::Target)
        );
        assert_eq!(
            CasObjectQuery::parse(Some("job_id=agent-1&lease_epoch=1&kind=weird"), true),
            Err(Error::Target)
        );
    }

    #[test]
    fn cas_have_matches_go_minimal_and_full_payloads() {
        let d1 = hex64(0xab);
        let d2 = hex64(0xcd);
        // Go Worker B minimal request omitting `v`.
        let minimal = serde_json::json!({
            "job_id": "agent-01",
            "lease_epoch": 1,
            "digests": [d1, d2],
        });
        let parsed_min = CasHaveRequest::parse(&json::to_vec(&minimal)).expect("minimal parse");
        assert_eq!(parsed_min.v, None);
        assert_eq!(parsed_min.digests.len(), 2);

        let too_many = CasHaveRequest {
            v: Some(VERSION),
            job_id: "agent-01".into(),
            lease_epoch: 1,
            digests: vec![d1.clone(); CAS_HAVE_MAX_DIGESTS + 1],
        };
        assert_eq!(
            too_many.validate(),
            Err(Error::Body("cas_have batch exceeds 4096 digests"))
        );

        let bad_digest = CasHaveRequest {
            v: Some(VERSION),
            job_id: "agent-01".into(),
            lease_epoch: 1,
            digests: vec!["sha256:NOTHEX".into()],
        };
        assert_eq!(bad_digest.validate(), Err(Error::Digest));

        let resp = CasHaveResponse {
            v: VERSION,
            have: vec![d1],
            missing: vec![d2],
            server_time_ms: 1_700_000_000_000,
        };
        assert_eq!(
            CasHaveResponse::parse(&json::to_vec(&resp)).expect("parse response"),
            resp
        );
    }

    #[test]
    fn checkpoint_matches_go_minimal_and_full_recovery_payloads() {
        // Go Worker B minimal JSON omitting `v`, `job_id`, and optional recovery metadata.
        let go_minimal = serde_json::json!({
            "lease_epoch": 2,
            "turn_seq": 5,
            "parent_snapshot": hex64(0x10),
            "snapshot": hex64(0x11),
            "source_event_id": "evt-0005",
            "idempotency_key": "agent-77:2:5",
        });
        let parsed_min = CheckpointRequest::parse_for_job(&json::to_vec(&go_minimal), "agent-77")
            .expect("go min");
        assert_eq!(parsed_min.v, None);
        assert_eq!(parsed_min.job_id, None);
        assert_eq!(parsed_min.turn_seq, 5);

        let full = CheckpointRequest {
            v: Some(VERSION),
            job_id: Some("agent-77".into()),
            lease_epoch: 2,
            turn_seq: 5,
            parent_snapshot: Some(hex64(0x10)),
            snapshot: hex64(0x11),
            source_event_id: "evt-0005".into(),
            idempotency_key: "agent-77:2:5".into(),
            context_bundle_digest: Some(hex64(0x22)),
            transcript_tail_digest: Some(hex64(0x33)),
            native_session_id: Some("claude-sess-9".into()),
            summary: Some("updated auth middleware\nfixed test".into()),
            delta_bytes: Some(1_280),
            reason: Some(CheckpointReason::Periodic),
        };
        let bytes = json::to_vec(&full);
        assert_eq!(
            CheckpointRequest::parse_for_job(&bytes, "agent-77").expect("parse full"),
            full
        );
        assert_eq!(
            CheckpointRequest::parse_for_job(&bytes, "other-job"),
            Err(Error::Body("checkpoint job_id mismatch"))
        );

        let zero_seq = CheckpointRequest {
            turn_seq: 0,
            ..full.clone()
        };
        assert_eq!(
            zero_seq.validate_for_job("agent-77"),
            Err(Error::Body("checkpoint invalid turn_seq"))
        );

        let ctrl_session = CheckpointRequest {
            native_session_id: Some("bad\nsession".into()),
            ..full
        };
        assert_eq!(
            ctrl_session.validate_for_job("agent-77"),
            Err(Error::Body("checkpoint invalid native_session_id"))
        );
    }
}
