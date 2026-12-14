//! The grant (section 3.1): pure data model in `spawn_core::node_proto::grant`,
//! signed envelopes (`SignedGrant` / `open_grant`) here.

use crate::codec::b64u;
use crate::json;
use crate::keys::{PublicKey, SigningKey, decode_signature};
use crate::{Error, Limit};

pub use spawn_core::node_proto::grant::{
    AgentInputs, AgentWorkspace, ArtifactRole, ArtifactUrl, CONTEXT_PACK_MAX_BYTES, GRANT_PREFIX,
    GateInputs, Grant, GrantInputs, JobKind, NODE_OWNED_ENV, grant_signing_input,
};

/// A grant as an answer carries it: the base64url of its exact JSON bytes
/// and the primary's signature.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SignedGrant {
    /// Unpadded base64url encoding of the exact JSON grant bytes.
    pub grant: String,
    /// Unpadded base64url Ed25519 signature produced by the primary key.
    pub sig: String,
}

impl SignedGrant {
    /// The gateway's side: sign `grant` (its exact bytes).
    pub fn sign(primary: &SigningKey, grant: &[u8]) -> Self {
        Self {
            grant: b64u(grant),
            sig: primary.sign_b64u(&grant_signing_input(grant)),
        }
    }

    /// The grant's bytes, decoded strictly; refused past the 32 KiB cap.
    pub fn bytes(&self) -> Result<Vec<u8>, Error> {
        decode_grant_bytes(&self.grant)
    }

    /// The node's side: verify, then parse those same bytes, then refuse a
    /// grant for another node or one that has expired at `now_ms`.
    pub fn open(
        &self,
        primary: &PublicKey,
        own_node_id: &str,
        now_ms: u64,
    ) -> Result<(Vec<u8>, Grant), Error> {
        let bytes = self.bytes()?;
        let grant = open_grant(primary, &bytes, &self.sig, own_node_id, now_ms)?;
        Ok((bytes, grant))
    }
}

/// Verifies stored grant bytes and their signature (base64url), then
/// parses and checks them as [`SignedGrant::open`] does.
pub fn open_grant(
    primary: &PublicKey,
    bytes: &[u8],
    sig: &str,
    own_node_id: &str,
    now_ms: u64,
) -> Result<Grant, Error> {
    if bytes.len() > Limit::Grant.bytes() {
        return Err(Error::TooLarge {
            limit: Limit::Grant,
            size: bytes.len(),
        });
    }
    primary.verify(&grant_signing_input(bytes), &decode_signature(sig)?)?;
    let grant: Grant = json::parse(bytes)?;
    grant.validate()?;
    if grant.node_id != own_node_id {
        return Err(Error::Grant("node_id is not this node's"));
    }
    if now_ms >= grant.expires_ms {
        return Err(Error::Grant("expired"));
    }
    Ok(grant)
}

fn decode_grant_bytes(text: &str) -> Result<Vec<u8>, Error> {
    let cap = Limit::Grant.bytes();
    // 4 characters per 3 bytes, unpadded.
    if text.len() > cap.div_ceil(3) * 4 {
        return Err(Error::TooLarge {
            limit: Limit::Grant,
            size: text.len() / 4 * 3,
        });
    }
    let len = text.len() / 4 * 3
        + match text.len() % 4 {
            0 => 0,
            2 => 1,
            3 => 2,
            _ => return Err(Error::Base64),
        };
    crate::codec::unb64u(text, len)
}
