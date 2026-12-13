//! `spawn-feature-baseline-v1`: a gate's signed record of which registry checks
//! passed on a commit. Not [`Canonical`](super::Canonical): its bytes start with
//! [`BASELINE_MAGIC`], so its signatures never verify as chain attestations.

use serde::{Deserialize, Serialize};

use super::chain::{TrustPolicy, decode_b64u_64};
use super::digest::Sha256;
use super::error::CoordError;
use super::text::Text;
use super::wire::RECORD_CAP;
use crate::id::CommitId;

/// The first line of every baseline attestation statement.
pub const BASELINE_MAGIC: &[u8] = b"spawn-feature-baseline-v1\n";

impl crate::feature_coverage::FeatureCheck {
    /// The `(kind, check)` pair a baseline run executes, `None` for review.
    pub fn run_parts(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Scenario { name } => Some(("scenario", name)),
            Self::Check { name } => Some(("check", name)),
            Self::Test { command } => Some(("test", command)),
            Self::Review {} => None,
        }
    }
}

/// One registry node's verification run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineCheckResult {
    /// The registry node id.
    pub id: String,
    /// [`baseline_check_digest`] of the check that ran.
    pub check_digest: Sha256,
    /// Exit code (`-1` when killed by a signal).
    pub exit: i32,
    /// Whether the run passed the non-vacuous pass rules.
    pub passed: bool,
    /// Tests counted in the output (`0` for scripts).
    pub tests: u32,
    /// Digest of the combined stdout and stderr.
    pub output_digest: Sha256,
}

/// What a gate verifier signs over a commit's baseline run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineAttestationStatement {
    /// The 40-hex lowercase commit the checks ran on.
    pub commit: CommitId,
    /// Digest of `docs/feature-map/registry.json` at `commit`.
    pub registry_digest: Sha256,
    /// The gate harness digest (`spawn-gate-verifier-v1`).
    pub verifier_digest: Sha256,
    /// The signing gate verifier identity.
    pub signer: Text<200>,
    /// Verifier-authored UTC epoch milliseconds when this baseline was signed.
    /// Optional on the wire only so legacy v1 attestations still decode
    /// canonically (and fail closed under TTL enforcement); `feature_verify`
    /// always signs a positive timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at_ms: Option<i64>,
    /// Results, strictly sorted by `id`.
    pub results: Vec<BaselineCheckResult>,
}

/// Domain-separated, length-prefixed digest of a check, shared by signer and verifier.
pub fn baseline_check_digest(kind: &str, check: &str) -> Sha256 {
    let (k, c) = (kind.len(), check.len());
    Sha256::of(format!("spawn-feature-check-v1\n{k}:{kind}{c}:{check}").as_bytes())
}

/// Whether `commit` is a canonical 40-character lowercase hex commit SHA.
pub fn is_commit_sha(commit: &str) -> bool {
    commit.len() == 40 && commit.bytes().all(|b| b"0123456789abcdef".contains(&b))
}

impl BaselineAttestationStatement {
    /// The signed bytes, [`BASELINE_MAGIC`] then compact JSON; refused for a
    /// commit not 40 lowercase hex digits and empty, unsorted or repeated ids.
    pub fn encode(&self) -> Result<Vec<u8>, CoordError> {
        let what = "baseline attestation";
        let invalid = |reason| CoordError::Invalid { what, reason };
        if !is_commit_sha(self.commit.as_str()) {
            return Err(invalid("commit is not 40 lowercase hex digits"));
        }
        if let Some(issued_at_ms) = self.issued_at_ms
            && issued_at_ms <= 0
        {
            return Err(invalid(
                "issued_at_ms must be a positive epoch millisecond timestamp",
            ));
        }
        let unsorted = self.results.windows(2).any(|w| w[0].id >= w[1].id);
        if unsorted || self.results.first().is_some_and(|r| r.id.is_empty()) {
            return Err(invalid("result ids are empty, unsorted or repeated"));
        }
        let mut bytes = BASELINE_MAGIC.to_vec();
        serde_json::to_writer(&mut bytes, self).expect("baseline statements serialize");
        let (len, cap) = (bytes.len(), RECORD_CAP);
        let too_large = CoordError::TooLarge { what, len, cap };
        if len > cap { Err(too_large) } else { Ok(bytes) }
    }

    /// The statement `bytes` encode, refused unless valid and canonical.
    pub fn decode(bytes: &[u8]) -> Result<Self, CoordError> {
        let json = bytes.strip_prefix(BASELINE_MAGIC);
        let parsed = serde_json::from_slice(json.ok_or(CoordError::BadMagic)?);
        let statement: Self = parsed.map_err(|error| CoordError::Parse(error.to_string()))?;
        if statement.encode()? != bytes {
            return Err(CoordError::NotCanonical);
        }
        Ok(statement)
    }

    /// As `verify_chain` verifies a gate: a trusted signer key, an approved
    /// `verifier_digest`, and its base64url signature over [`Self::encode`].
    pub fn verify_trusted<F>(&self, signature: &str, trust: &TrustPolicy, verify: F) -> bool
    where
        F: Fn(&[u8; 32], &[u8], &[u8]) -> bool,
    {
        let key = trust.trusted_gate_key(self.signer.as_str(), &self.verifier_digest);
        let (Some(key), Ok(message)) = (key, self.encode()) else {
            return false;
        };
        decode_b64u_64(signature).is_some_and(|sig| verify(key, &message, &sig))
    }
}
