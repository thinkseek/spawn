//! Gateway response signing and verification (section 2.3).

use serde::{Deserialize, Serialize};

use crate::codec::sha256_hex;
use crate::keys::{PublicKey, SigningKey, decode_signature};
use crate::refusal::Refusal;
use crate::{Envelope, Error, VERSION, json};

/// First line of the response signing input.
pub const RESPONSE_PREFIX: &str = "spawn-node-resp-v1";
/// Header carrying the primary gateway key id.
pub const HEADER_PRIMARY_KEY: &str = "Spawn-Primary-Key";
/// Header carrying the base64url primary Ed25519 signature.
pub const HEADER_PRIMARY_SIG: &str = "Spawn-Primary-Sig";

/// Request `(node_id, boot_id, seq)` bound into a signed response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestId<'a> {
    /// 64-char hex node identifier.
    pub node_id: &'a str,
    /// 32-char lowercase hex boot identifier.
    pub boot_id: &'a str,
    /// Request sequence number.
    pub seq: u64,
}

impl Envelope {
    /// Request identity bound into the response signature.
    pub fn id(&self) -> RequestId<'_> {
        RequestId {
            node_id: &self.node_id,
            boot_id: &self.boot_id,
            seq: self.seq,
        }
    }
}

/// Seven signed lines of a gateway response, each terminated by `\n`.
pub fn response_signing_input(
    status: u16,
    request: RequestId<'_>,
    server_time_ms: u64,
    body: &[u8],
) -> Vec<u8> {
    format!(
        "{RESPONSE_PREFIX}\n{status}\n{}\n{}\n{}\n{server_time_ms}\n{}\n",
        request.node_id,
        request.boot_id,
        request.seq,
        sha256_hex(body)
    )
    .into_bytes()
}

/// Signed response header pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseSignature {
    /// `Spawn-Primary-Key`: primary key id.
    pub primary_key: String,
    /// `Spawn-Primary-Sig`: base64url signature.
    pub sig: String,
}

impl ResponseSignature {
    /// Return both response signature headers in canonical order.
    pub fn to_headers(&self) -> [(&'static str, String); 2] {
        [
            (HEADER_PRIMARY_KEY, self.primary_key.clone()),
            (HEADER_PRIMARY_SIG, self.sig.clone()),
        ]
    }
}

/// Sign a gateway response binding `(status, request, server_time_ms, body)`.
pub fn sign_response(
    primary: &SigningKey,
    status: u16,
    request: RequestId<'_>,
    server_time_ms: u64,
    body: &[u8],
) -> ResponseSignature {
    ResponseSignature {
        primary_key: primary.public_key().key_id(),
        sig: primary.sign_b64u(&response_signing_input(
            status,
            request,
            server_time_ms,
            body,
        )),
    }
}

#[derive(Deserialize)]
struct ServerTime {
    server_time_ms: u64,
}

/// Verify a gateway response signature and return its authenticated `server_time_ms`.
pub fn verify_response(
    primary: &PublicKey,
    status: u16,
    request: RequestId<'_>,
    primary_key_header: &str,
    sig_header: &str,
    body: &[u8],
) -> Result<u64, Error> {
    if primary_key_header != primary.key_id() {
        return Err(Error::Signature);
    }
    let sig = decode_signature(sig_header)?;
    let ServerTime { server_time_ms } = json::parse(body)?;
    primary.verify(
        &response_signing_input(status, request, server_time_ms, body),
        &sig,
    )?;
    Ok(server_time_ms)
}

/// JSON body of every refusal response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalBody {
    /// Protocol version (`1`).
    pub v: u64,
    /// Wire error string mapped from [`Refusal`].
    pub error: String,
    /// Gateway clock timestamp in Unix milliseconds.
    pub server_time_ms: u64,
}

impl RefusalBody {
    /// Build a refusal body from a typed [`Refusal`] and timestamp.
    pub fn new(refusal: Refusal, server_time_ms: u64) -> Self {
        Self {
            v: VERSION,
            error: refusal.error().to_string(),
            server_time_ms,
        }
    }

    /// Serialize to canonical JSON bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }

    /// Map `(status, self.error)` back to a typed [`Refusal`].
    pub fn refusal(&self, status: u16) -> Option<Refusal> {
        Refusal::from_wire(status, &self.error)
    }
}
