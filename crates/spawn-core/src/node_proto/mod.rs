//! Pure data model, validation and wire codecs for `spawn-node` v1.

pub mod agent;
pub mod agent_events;
pub mod cas_batch;
pub mod cas_sync;
pub mod codec;
pub mod grant;
pub mod handoff;
pub mod json;
/// Cairn-verified zero-unsafe lease failover & self-fence grace kernel
/// (`spec/cairn/lease_fence.ca`, `spec/cairn/lease_fence.proof.json`).
#[allow(missing_docs, clippy::manual_range_contains)]
#[rustfmt::skip]
pub mod lease_fence_verified;
pub mod raw_archive;
pub mod recovery;
pub mod refusal;
pub mod result;
/// Cairn-verified zero-unsafe ResultMeta §6.2 outcome and wrapper-disposition kernel
/// (`spec/cairn/result_outcome.ca`, `spec/cairn/result_outcome.proof.json`).
#[allow(missing_docs)]
#[rustfmt::skip]
pub mod result_outcome_verified;
pub mod spec;
pub mod target;
/// Cairn-verified zero-unsafe storage-tier watermarks, hysteresis & beat bounds kernel
/// (`spec/cairn/tier_watermarks.ca`, `spec/cairn/tier_watermarks.proof.json`).
#[allow(missing_docs, clippy::manual_range_contains)]
#[rustfmt::skip]
pub mod tier_watermarks_verified;
pub mod usage_report;

pub use refusal::{Reaction, Refusal};
pub use target::{artifact_path, check_target, is_job_id, strip_public_prefix};

/// The protocol version every body carries as `"v"`.
pub const VERSION: u64 = 1;

/// The size caps of the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// A heartbeat body: hard cap 4 KB.
    Beat,
    /// A CAS presence-probe request batch: 512 KiB.
    CasHave,
    /// A single CAS object/chunk/tree/snapshot/commit/chunk-index transfer: 4 MiB.
    CasObject,
    /// An SCB1 `batch-put` binary body: 16 MiB payload plus 64 KiB framing.
    CasBatch,
    /// An SCB1 `batch-get` signed JSON request: 256 KiB.
    CasBatchGet,
    /// A workspace checkpoint declaration: 64 KiB.
    Checkpoint,
    /// A spec body: 64 KB.
    Spec,
    /// A batch of locally fused `agent.observed` events: 256 KiB.
    AgentEvents,
    /// An enroll body: a spec plus the token and the key.
    Enroll,
    /// A GET carries no body.
    GetBody,
    /// A grant's JSON bytes: under 32 KiB.
    Grant,
    /// A result's metadata line: 256 KiB.
    ResultMeta,
    /// A result's log: 32 MiB.
    ResultLog,
    /// An agent result's git bundle (its work since the base): 64 MiB.
    ResultBundle,
    /// A result's `verdict_raw`: 64 KiB.
    Verdict,
    /// A raw session segment's metadata JSON line: 16 KiB.
    RawSessionMeta,
    /// A raw session segment's `SRW1` ciphertext payload: 16 MiB.
    RawSessionCiphertext,
}

impl Limit {
    /// The largest size allowed, in bytes.
    pub const fn bytes(self) -> usize {
        match self {
            Self::Beat => 4096,
            Self::CasHave => 512 * 1024,
            Self::CasObject => 4 * 1024 * 1024,
            Self::CasBatch => cas_batch::CAS_BATCH_MAX_BODY,
            Self::CasBatchGet => cas_batch::CAS_BATCH_GET_MAX_BODY,
            Self::Checkpoint | Self::Spec | Self::Verdict => 64 * 1024,
            Self::AgentEvents | Self::ResultMeta => 256 * 1024,
            Self::Enroll => 64 * 1024 + 1024,
            Self::GetBody => 0,
            Self::Grant => 32 * 1024,
            Self::ResultLog => 32 * 1024 * 1024,
            Self::ResultBundle => 64 * 1024 * 1024,
            Self::RawSessionMeta => raw_archive::MAX_RAW_SESSION_META_BYTES,
            Self::RawSessionCiphertext => raw_archive::MAX_RAW_SESSION_CIPHERTEXT_BYTES,
        }
    }
}

/// Why the protocol refused some bytes. [`Error::refusal`] gives the
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Field was not valid unpadded base64url.
    #[error("not strict unpadded base64url")]
    Base64,
    /// Integer encoding was not canonical decimal strictly below `2^53`.
    #[error("not a canonical decimal below 2^53")]
    Decimal,
    /// Malformed strict JSON syntax or unsupported literal (`{0}` details the failure).
    #[error("json: {0}")]
    Json(&'static str),
    /// Parsed JSON did not match the expected object/type shape.
    #[error("json shape: {0}")]
    Shape(String),
    /// Request target path did not match any `spawn-node` v1 route grammar.
    #[error("bad request target")]
    Target,
    /// HTTP method is not valid for the route.
    #[error("bad method")]
    Method,
    /// Header value failed syntax or bounds validation.
    #[error("bad header {0}")]
    Header(&'static str),
    /// Required protocol header was omitted.
    #[error("missing header {0}")]
    MissingHeader(&'static str),
    /// Body exceeded the [`Limit`] cap for this message kind.
    #[error("{size} bytes, over the {limit:?} cap")]
    TooLarge {
        /// Which protocol limit was exceeded.
        limit: Limit,
        /// Actual byte length observed.
        size: usize,
    },
    /// Body payload failed schema or semantic validation.
    #[error("bad body: {0}")]
    Body(&'static str),
    /// Ed25519 request or grant signature failed verification.
    #[error("signature does not verify")]
    Signature,
    /// Public or signing key was malformed or not on the expected curve.
    #[error("bad Ed25519 key")]
    Key,
    /// Grant semantic check failed.
    #[error("grant: {0}")]
    Grant(&'static str),
    /// Grant `env` attempted to set a node-reserved variable name.
    #[error("grant env names {0}, which the node sets itself")]
    ForbiddenEnv(String),
    /// An agent grant's `env` named a variable outside
    #[error("agent grant env names {0}, which is not in AGENT_GRANT_ENV")]
    AgentEnv(String),
    /// Content digest string did not match `sha256:<64 lowercase hex>`.
    #[error("bad content digest")]
    Digest,
    /// Artifact or payload bytes did not match the expected digest.
    #[error("bytes do not hash to the content digest")]
    DigestMismatch,
    /// Enrollment token was malformed or unparseable.
    #[error("bad enroll token")]
    Token,
    /// Node primary key did not match the enrollment token's pin.
    #[error("primary key does not match the token's pin")]
    PinMismatch,
    /// Uploaded result log bytes or digest mismatched metadata `log_bytes` / `log_sha256`.
    #[error("log does not match log_bytes / log_sha256")]
    LogMismatch,
}

impl Error {
    /// The refusal the gateway answers for this error.
    pub fn refusal(&self) -> Refusal {
        match self {
            Self::Signature | Self::Key => Refusal::BadSignature,
            Self::TooLarge {
                limit:
                    Limit::ResultMeta
                    | Limit::ResultLog
                    | Limit::ResultBundle
                    | Limit::CasObject
                    | Limit::CasBatch
                    | Limit::CasBatchGet
                    | Limit::RawSessionMeta
                    | Limit::RawSessionCiphertext,
                ..
            } => Refusal::TooLarge,
            _ => Refusal::BadRequest,
        }
    }
}

/// Splits `meta_line\ntail`, enforcing the metadata and tail size caps.
pub(super) fn split_body_with<'a>(
    body: &'a [u8],
    meta: Limit,
    tail_max: usize,
    tail_limit: Limit,
    missing_meta: &'static str,
) -> Result<(&'a [u8], &'a [u8]), Error> {
    let cap = meta.bytes();
    let Some(newline) = body[..body.len().min(cap + 1)]
        .iter()
        .position(|&b| b == b'\n')
    else {
        return Err(if body.len() > cap {
            Error::TooLarge {
                limit: meta,
                size: body.len(),
            }
        } else {
            Error::Body(missing_meta)
        });
    };
    let (meta_line, tail) = (&body[..newline], &body[newline + 1..]);
    if tail.len() > tail_max {
        return Err(Error::TooLarge {
            limit: tail_limit,
            size: tail.len(),
        });
    }
    Ok((meta_line, tail))
}
