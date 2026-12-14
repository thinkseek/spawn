//! Enrollment tokens and primary key pinning (section 2.5).

use serde::{Deserialize, Serialize};

use crate::codec::{b64u, sha256_hex, unb64u};
use crate::keys::PublicKey;
use crate::spec::NodeSpec;
use crate::{Error, VERSION};

/// Enrollment token prefix (`sne1`).
pub const TOKEN_PREFIX: &str = "sne1";
/// Number of primary-key SHA-256 bytes pinned in a token.
pub const PIN_LEN: usize = 16;

/// Enrollment token (`sne1.<secret>.<pin>`).
#[derive(Clone, PartialEq, Eq)]
pub struct EnrollToken {
    text: String,
    secret: [u8; 32],
    pin: [u8; PIN_LEN],
}

impl EnrollToken {
    /// Build a token from a 32-byte secret pinning `primary`.
    pub fn new(secret: [u8; 32], primary: &PublicKey) -> Self {
        let mut pin = [0; PIN_LEN];
        pin.copy_from_slice(&primary.fingerprint()[..PIN_LEN]);
        Self {
            text: format!("{TOKEN_PREFIX}.{}.{}", b64u(&secret), b64u(&pin)),
            secret,
            pin,
        }
    }

    /// Parse an exact token line (no whitespace).
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut parts = text.split('.');
        let (Some(TOKEN_PREFIX), Some(secret), Some(pin), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(Error::Token);
        };
        let secret = unb64u(secret, 32)
            .and_then(|b| b.try_into().map_err(|_| Error::Token))
            .map_err(|_| Error::Token)?;
        let pin = unb64u(pin, PIN_LEN)
            .and_then(|b| b.try_into().map_err(|_| Error::Token))
            .map_err(|_| Error::Token)?;
        Ok(Self {
            text: text.to_string(),
            secret,
            pin,
        })
    }

    /// Full serialized token string (`sne1.<secret>.<pin>`).
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Raw 32-byte enrollment secret.
    pub fn secret(&self) -> &[u8; 32] {
        &self.secret
    }

    /// 16-byte primary key fingerprint pin.
    pub fn pin(&self) -> &[u8; PIN_LEN] {
        &self.pin
    }

    /// Lowercase hex SHA-256 of the full token string.
    pub fn sha256(&self) -> String {
        sha256_hex(self.text.as_bytes())
    }

    /// True when `primary`'s SHA-256 starts with this token's pin.
    pub fn pins(&self, primary: &PublicKey) -> bool {
        primary.fingerprint()[..PIN_LEN] == self.pin
    }

    /// Decode `primary_pubkey_b64u` and accept only if pinned by this token.
    pub fn accept_primary(&self, primary_pubkey_b64u: &str) -> Result<PublicKey, Error> {
        let key = PublicKey::from_b64u(primary_pubkey_b64u)?;
        self.pins(&key).then_some(key).ok_or(Error::PinMismatch)
    }
}

impl std::fmt::Debug for EnrollToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnrollToken")
            .field("sha256", &self.sha256())
            .finish_non_exhaustive()
    }
}

/// `POST /node/v1/enroll` request body (signed by the enrolling key with seq 0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollRequest {
    /// Protocol version (must equal [`VERSION`]).
    pub v: u64,
    /// Raw serialized enrollment token string.
    pub token: String,
    /// Base64url-encoded 32-byte Ed25519 public key of the enrolling node.
    pub pubkey: String,
    /// Node specification advertised during enrollment.
    pub spec: NodeSpec,
}

impl EnrollRequest {
    /// Decode the enrolling node's public key.
    pub fn pubkey(&self) -> Result<PublicKey, Error> {
        PublicKey::from_b64u(&self.pubkey)
    }

    /// Parse and validate the request's enrollment token.
    pub fn token(&self) -> Result<EnrollToken, Error> {
        EnrollToken::parse(&self.token)
    }

    /// Validate protocol version, public key, token, and node spec.
    pub fn validate(&self) -> Result<(), Error> {
        crate::ensure_body(self.v == VERSION, "v")?;
        self.pubkey()?;
        self.token()?;
        self.spec.validate()
    }
}

/// Gateway response to `POST /node/v1/enroll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollAnswer {
    /// Protocol version (`1`).
    pub v: u64,
    /// Primary gateway clock timestamp in Unix milliseconds.
    pub server_time_ms: u64,
    /// Base64url-encoded 32-byte Ed25519 public key of the primary gateway.
    pub primary_pubkey: String,
}
