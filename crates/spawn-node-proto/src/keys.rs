//! Ed25519 identities and key IDs (`SHA-256(pubkey)`).

use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

use crate::Error;
use crate::codec::{b64u, sha256, sha256_hex, unb64u};

/// Length of an Ed25519 signature in bytes.
pub const SIGNATURE_LEN: usize = 64;

/// Ed25519 signing key pair (node or primary gateway).
pub struct SigningKey {
    pair: Ed25519KeyPair,
}

impl SigningKey {
    /// Build a key pair from a 32-byte RFC 8032 seed.
    pub fn from_seed(seed: &[u8; 32]) -> Result<Self, Error> {
        Ed25519KeyPair::from_seed_unchecked(seed)
            .map(|pair| Self { pair })
            .map_err(|_| Error::Key)
    }

    /// Return the verifying public key.
    pub fn public_key(&self) -> PublicKey {
        let mut raw = [0; 32];
        raw.copy_from_slice(self.pair.public_key().as_ref());
        PublicKey(raw)
    }

    /// Produce a raw 64-byte Ed25519 signature of `message`.
    pub fn sign(&self, message: &[u8]) -> [u8; SIGNATURE_LEN] {
        let mut out = [0; SIGNATURE_LEN];
        out.copy_from_slice(self.pair.sign(message).as_ref());
        out
    }

    /// Produce an unpadded base64url signature of `message`.
    pub fn sign_b64u(&self, message: &[u8]) -> String {
        b64u(&self.sign(message))
    }
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKey")
            .field("key_id", &self.public_key().key_id())
            .finish_non_exhaustive()
    }
}

/// Raw 32-byte Ed25519 public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey(pub [u8; 32]);

impl PublicKey {
    /// Decode a 32-byte public key from strict unpadded base64url.
    pub fn from_b64u(text: &str) -> Result<Self, Error> {
        let bytes = unb64u(text, 32).map_err(|_| Error::Key)?;
        Ok(Self(bytes.try_into().map_err(|_| Error::Key)?))
    }

    /// Encode the raw public key as unpadded base64url.
    pub fn to_b64u(&self) -> String {
        b64u(&self.0)
    }

    /// Raw SHA-256 fingerprint of the public key.
    pub fn fingerprint(&self) -> [u8; 32] {
        sha256(&self.0)
    }

    /// Lowercase hex SHA-256 key identifier (`node_id` or `Spawn-Primary-Key`).
    pub fn key_id(&self) -> String {
        sha256_hex(&self.0)
    }

    /// Verify a raw 64-byte signature over `message`.
    pub fn verify(&self, message: &[u8], sig: &[u8]) -> Result<(), Error> {
        if sig.len() != SIGNATURE_LEN {
            return Err(Error::Signature);
        }
        UnparsedPublicKey::new(&ED25519, &self.0)
            .verify(message, sig)
            .map_err(|_| Error::Signature)
    }
}

pub(crate) fn decode_signature(sig: &str) -> Result<Vec<u8>, Error> {
    unb64u(sig, SIGNATURE_LEN).map_err(|_| Error::Header("signature"))
}
