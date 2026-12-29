//! Wire schema and validation for `POST /node/v1/raw-sessions/segments`:
//! source-encrypted (`SRW1`) verbatim raw session archival from DB-blind nodes.

use serde::{Deserialize, Serialize};

use super::codec::is_lower_hex;
use super::json;
use super::target::is_job_id;
use super::{Error, Limit, VERSION};

/// Canonical node-protocol path for uploading a source-encrypted raw session segment.
pub const RAW_SESSION_SEGMENTS_PATH: &str = "/node/v1/raw-sessions/segments";

/// Optional heartbeat `Ack.features` capability key for source-encrypted raw archival.
pub const FEATURE_RAW_ARCHIVE: &str = "raw-archive";

/// Version of [`FEATURE_RAW_ARCHIVE`].
pub const FEATURE_RAW_ARCHIVE_VERSION: u64 = 1;

/// Magic header prefix required on every `SRW1` sealed payload.
pub const SRW1_MAGIC: [u8; 4] = *b"SRW1";

/// Fixed byte length of an `SRW1` binary container header:
/// `magic[4] || flags[1] || reserved[3] || recipient_key_id[8] || ephemeral_pub[32] || nonce_prefix[4]`.
pub const SRW1_HEADER_LEN: usize = 52;

/// Header flag indicating the decrypted payload is RFC 1952 `gzip`-compressed plaintext.
pub const SRW1_FLAG_GZIP: u8 = 0x01;

/// Bitmask of all `SRW1` header flags understood by this build.
pub const SRW1_KNOWN_FLAGS: u8 = SRW1_FLAG_GZIP;

/// Maximum allowed plaintext length after decompressing an `SRW1_FLAG_GZIP` container (`16 MiB`).
pub const MAX_SRW1_DECOMPRESSED_BYTES: usize = MAX_RAW_SESSION_CIPHERTEXT_BYTES;

/// Plaintext chunk size (64 KiB) used by `SRW1` chunked AES-256-GCM sealing.
pub const SRW1_CHUNK_PLAIN_BYTES: usize = 64 * 1024;

/// Human-readable prefix for an encoded X25519 public sealing key (`srw1pub_<43 b64url>`).
pub const SRW1_PUBKEY_PREFIX: &str = "srw1pub_";

/// Human-readable prefix for an encoded X25519 private decryption key (`srw1sec_<43 b64url>`).
pub const SRW1_SECKEY_PREFIX: &str = "srw1sec_";

/// Maximum metadata JSON line length in bytes (`16 KiB`).
pub const MAX_RAW_SESSION_META_BYTES: usize = 16 * 1024;

/// Maximum encrypted segment payload length in bytes (`16 MiB`).
pub const MAX_RAW_SESSION_CIPHERTEXT_BYTES: usize = 16 * 1024 * 1024;

/// Closed taxonomy of raw session origins across the fleet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawSourceKind {
    /// Remote agent job executed by `spawn-node` (structured or PTY, Keep or static home).
    SpawnRemoteJob,
    /// Local Spawn Bridge transcript archived under `<workspace>/.transcripts`.
    SpawnBridge,
    /// Per-node Guardian agent session.
    Guardian,
    /// T3 Code interactive session transcripts.
    T3Code,
    /// Direct local Claude Code CLI/tmux session.
    ClaudeCli,
    /// Direct local Codex CLI/tmux session.
    CodexCli,
    /// Direct local Agy / Antigravity CLI session.
    AgyCli,
    /// Direct local Gemini CLI session.
    GeminiCli,
    /// PA harness pre-compaction WAL or Codex JSON-RPC wire archive.
    PaWal,
    /// PA cloud phone VLM turn trace / screenshot archive.
    PaPhone,
    /// Other configured host session root.
    Other,
}

impl RawSourceKind {
    /// Wire snake_case representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpawnRemoteJob => "spawn_remote_job",
            Self::SpawnBridge => "spawn_bridge",
            Self::Guardian => "guardian",
            Self::T3Code => "t3_code",
            Self::ClaudeCli => "claude_cli",
            Self::CodexCli => "codex_cli",
            Self::AgyCli => "agy_cli",
            Self::GeminiCli => "gemini_cli",
            Self::PaWal => "pa_wal",
            Self::PaPhone => "pa_phone",
            Self::Other => "other",
        }
    }
}

/// Closed taxonomy of verbatim artifact payloads stored in an `SRW1` segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawArtifactKind {
    /// Native engine JSONL transcript (`claude`, `codex` rollout, `agy` `transcript_full.jsonl`).
    NativeTranscript,
    /// Verbatim raw stdin/stdout structured wire JSONL captured at the harness boundary.
    WireLog,
    /// Task prompt / context brief attached to a job.
    PromptBrief,
    /// PA write-ahead log snapshot or raw Codex bridge wire log.
    PaWal,
    /// PA phone VLM step trace or PNG screenshot.
    PaPhoneTrace,
    /// Auxiliary session file (subagent transcript, metadata sidecar).
    SessionSidecar,
}

impl RawArtifactKind {
    /// Wire snake_case representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NativeTranscript => "native_transcript",
            Self::WireLog => "wire_log",
            Self::PromptBrief => "prompt_brief",
            Self::PaWal => "pa_wal",
            Self::PaPhoneTrace => "pa_phone_trace",
            Self::SessionSidecar => "session_sidecar",
        }
    }
}

/// Signed metadata line preceding `\n` and the `SRW1` ciphertext body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSessionSegmentMeta {
    /// Protocol version (`1`).
    pub v: u64,
    /// Cell identifier the uploading node belongs to.
    pub cell_id: String,
    /// Session origin classification.
    pub source_kind: RawSourceKind,
    /// Engine name (`claude`, `codex`, `agy`, `gemini`, `pa`, `other`).
    pub engine: String,
    /// Payload artifact kind.
    pub artifact_kind: RawArtifactKind,
    /// Deterministic stream key scoped to this node and source file.
    pub session_key: String,
    /// Sanitized relative logical path for human-readable restore layout.
    pub logical_path: String,
    /// Optional Spawn remote job ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// Optional Spawn remote job lease epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
    /// Optional Spawn session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_session_id: Option<String>,
    /// Optional engine native session/thread identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    /// File incarnation generation (incremented when a source file is truncated/rewritten).
    pub generation: u64,
    /// Starting byte offset of this segment in the uncompressed plaintext file.
    pub byte_offset: u64,
    /// Exact plaintext byte length of this segment (`>= 1`).
    pub plain_bytes: u64,
    /// Lowercase 64-hex SHA-256 of the plaintext segment bytes.
    pub plain_sha256: String,
    /// Exact `SRW1` ciphertext byte length following `\n`.
    pub ciphertext_bytes: u64,
    /// Lowercase 64-hex SHA-256 of the `SRW1` ciphertext bytes.
    pub ciphertext_sha256: String,
    /// Lowercase 16-hex recipient public-key identifier (`sha256(pub)[..8]`).
    pub recipient_key_id: String,
    /// Capture timestamp in Unix epoch milliseconds.
    pub captured_at_ms: u64,
}

impl RawSessionSegmentMeta {
    /// Parse strict JSON and validate every field and bound.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::RawSessionMeta.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::RawSessionMeta,
                size: bytes.len(),
            });
        }
        let meta: Self = json::parse(bytes)?;
        meta.validate()?;
        Ok(meta)
    }

    /// Validate all structural, length, and digest invariants.
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Body("v"));
        }
        if !valid_token(&self.cell_id, 64) {
            return Err(Error::Body("cell_id"));
        }
        if !valid_engine(&self.engine) {
            return Err(Error::Body("engine"));
        }
        if !valid_bounded_key(&self.session_key, 256) {
            return Err(Error::Body("session_key"));
        }
        if !valid_logical_path(&self.logical_path) {
            return Err(Error::Body("logical_path"));
        }
        if let Some(job_id) = self.job_id.as_deref()
            && !is_job_id(job_id)
        {
            return Err(Error::Body("job_id"));
        }
        if let Some(session_id) = self.spawn_session_id.as_deref()
            && !valid_bounded_key(session_id, 128)
        {
            return Err(Error::Body("spawn_session_id"));
        }
        if let Some(native_id) = self.native_session_id.as_deref()
            && !valid_bounded_key(native_id, 256)
        {
            return Err(Error::Body("native_session_id"));
        }
        if self.plain_bytes == 0 || self.plain_bytes > MAX_RAW_SESSION_CIPHERTEXT_BYTES as u64 {
            return Err(Error::Body("plain_bytes"));
        }
        if !is_lower_hex(&self.plain_sha256, 64) {
            return Err(Error::Body("plain_sha256"));
        }
        if self.ciphertext_bytes < SRW1_HEADER_LEN as u64
            || self.ciphertext_bytes > MAX_RAW_SESSION_CIPHERTEXT_BYTES as u64
        {
            return Err(Error::Body("ciphertext_bytes"));
        }
        if !is_lower_hex(&self.ciphertext_sha256, 64) {
            return Err(Error::Body("ciphertext_sha256"));
        }
        if !is_lower_hex(&self.recipient_key_id, 16) {
            return Err(Error::Body("recipient_key_id"));
        }
        if self.captured_at_ms == 0 {
            return Err(Error::Body("captured_at_ms"));
        }
        Ok(())
    }

    /// Canonical compact JSON line (signed bytes, without trailing `\n`).
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }
}

/// Signed control-plane response for `POST /node/v1/raw-sessions/segments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSessionSegmentAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Server timestamp in Unix epoch milliseconds.
    pub server_time_ms: u64,
    /// Ledger row ID in `spawn_raw_session_segments`.
    pub segment_id: i64,
    /// True when the exact `(node_id, session_key, generation, byte_offset, plain_sha256)` already existed.
    pub deduplicated: bool,
    /// Backend that durably persisted the ciphertext (`"s3"` or `"local"`).
    pub storage_backend: String,
    /// Immutable content-addressed object key or relative path.
    pub storage_key: String,
}

/// Encodes `meta_line\nciphertext` for `POST /node/v1/raw-sessions/segments`.
pub fn build_body(meta_line: &[u8], ciphertext: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(meta_line.len() + 1 + ciphertext.len());
    out.extend_from_slice(meta_line);
    out.push(b'\n');
    out.extend_from_slice(ciphertext);
    out
}

/// Splits `meta_line\nciphertext`, enforcing metadata and ciphertext size caps.
pub fn split_body(body: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    super::split_body_with(
        body,
        Limit::RawSessionMeta,
        Limit::RawSessionCiphertext.bytes(),
        Limit::RawSessionCiphertext,
        "raw session segment missing metadata line",
    )
}

/// Validates an encoded `SRW1` public key string (`srw1pub_<43 base64url chars>`).
pub fn is_valid_pubkey_str(raw: &str) -> bool {
    let Some(encoded) = raw.strip_prefix(SRW1_PUBKEY_PREFIX) else {
        return false;
    };
    encoded.len() == 43
        && encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Validates a fixed 52-byte `SRW1` header prefix and returns its 16-hex `recipient_key_id`.
pub fn inspect_srw1_header(header: &[u8]) -> Result<String, Error> {
    if header.len() < SRW1_HEADER_LEN {
        return Err(Error::Body("srw1 header too short"));
    }
    if header[0..4] != SRW1_MAGIC {
        return Err(Error::Body("srw1 bad magic"));
    }
    if (header[4] & !SRW1_KNOWN_FLAGS) != 0 || header[5..8] != [0, 0, 0] {
        return Err(Error::Body("srw1 unsupported flags"));
    }
    let mut id = String::with_capacity(16);
    for &b in &header[8..16] {
        use std::fmt::Write as _;
        let _ = write!(id, "{b:02x}");
    }
    Ok(id)
}

fn valid_token(text: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_engine(text: &str) -> bool {
    (1..=32).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn valid_bounded_key(text: &str, max_len: usize) -> bool {
    (1..=max_len).contains(&text.len())
        && !text.chars().any(char::is_control)
        && !text.contains('\0')
}

fn valid_logical_path(path: &str) -> bool {
    (1..=512).contains(&path.len())
        && !path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_meta_and_header() {
        let mut hdr = [0u8; SRW1_HEADER_LEN];
        hdr[0..4].copy_from_slice(&SRW1_MAGIC);
        hdr[8..16].copy_from_slice(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        assert_eq!(inspect_srw1_header(&hdr).unwrap(), "0123456789abcdef");
        hdr[4] = SRW1_FLAG_GZIP;
        assert_eq!(inspect_srw1_header(&hdr).unwrap(), "0123456789abcdef");
        for bad in [0x02u8, 0xff] {
            hdr[4] = bad;
            assert!(inspect_srw1_header(&hdr).is_err());
        }
        hdr[4] = SRW1_FLAG_GZIP;
        hdr[5] = 1;
        assert!(inspect_srw1_header(&hdr).is_err());
        hdr[5] = 0;

        let meta = RawSessionSegmentMeta {
            v: VERSION,
            cell_id: "c0".into(),
            source_kind: RawSourceKind::SpawnRemoteJob,
            engine: "claude".into(),
            artifact_kind: RawArtifactKind::NativeTranscript,
            session_key: "job:agent-1:native".into(),
            logical_path: "jobs/agent-1/native.jsonl".into(),
            job_id: Some("agent-1".into()),
            lease_epoch: Some(1),
            spawn_session_id: Some("sess_1".into()),
            native_session_id: Some("uuid-1".into()),
            generation: 0,
            byte_offset: 0,
            plain_bytes: 128,
            plain_sha256: "a".repeat(64),
            ciphertext_bytes: 200,
            ciphertext_sha256: "b".repeat(64),
            recipient_key_id: "0123456789abcdef".into(),
            captured_at_ms: 1_796_000_000_000,
        };
        let encoded = meta.to_bytes();
        assert_eq!(RawSessionSegmentMeta::parse(&encoded).unwrap(), meta);
        let body = build_body(&encoded, &hdr);
        let (m, ct) = split_body(&body).unwrap();
        assert_eq!(m, encoded.as_slice());
        assert_eq!(ct, hdr.as_slice());
    }
}
