//! `Sha256`: the content address of a coordination record and of the D6
//! objects records cite (snapshots, blobs). `spawn-core` cannot depend on
//! `spawn-cas`, so this is its own newtype, written and parsed exactly as
//! `spawn_cas::Digest` is (`sha256:<64 lowercase hex>`, `docs/d6-cas-v1.md`
//! §1): the same text names the same object on both sides.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::error::CoordError;
use crate::node_proto::codec::{hex, sha256, unhex};

/// The algorithm prefix of every digest.
const PREFIX: &str = "sha256:";

/// A SHA-256 content address. It holds the raw bytes, which order the same
/// way as the lowercase hex text, so a set of digests sorts identically in
/// memory and on the wire.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256([u8; 32]);

impl Sha256 {
    /// The digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha256(bytes))
    }

    /// The 32 raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl FromStr for Sha256 {
    type Err = CoordError;

    /// Exactly `sha256:` and 64 lowercase hex digits; anything else (no
    /// prefix, another algorithm, uppercase, a short digest) is refused.
    fn from_str(text: &str) -> Result<Self, CoordError> {
        let invalid = |reason| CoordError::Invalid {
            what: "digest",
            reason,
        };
        let digits = text
            .strip_prefix(PREFIX)
            .ok_or_else(|| invalid("no `sha256:` prefix"))?;
        let raw = unhex(digits, 64)
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .ok_or_else(|| invalid("not 64 lowercase hex digits"))?;
        Ok(Self(raw))
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{PREFIX}{}", hex(&self.0))
    }
}

impl fmt::Debug for Sha256 {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sha256({self})")
    }
}

impl Serialize for Sha256 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Sha256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
