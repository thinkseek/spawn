//! `spawn-context-v1`: the one byte form of every coordination record.

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::digest::Sha256;
use super::error::CoordError;

/// The first line of every `spawn-context-v1` record.
pub const MAGIC: &[u8] = b"spawn-context-v1\n";

/// Most bytes a record's encoding may take, magic line included: 64 KiB,
pub const RECORD_CAP: usize = 64 * 1024;

/// Most bytes of a decision's text: 2 KiB.
pub const DECISION_CAP: usize = 2 * 1024;

/// Most bytes of a rendered wake, the coordinator view or bundle delta typed
pub const WAKE_CAP: usize = 12 * 1024;

/// Encode any canonical `spawn-context-v1` value (owned or borrowed) within [`RECORD_CAP`].
pub(super) fn encode_canonical<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, CoordError> {
    let mut bytes = MAGIC.to_vec();
    serde_json::to_writer(&mut bytes, value)
        .expect("records serialize: no maps, no floats, every field infallible");
    within_cap(bytes.len())?;
    Ok(bytes)
}

/// `sha256:` over the canonical `spawn-context-v1` bytes of `value`.
pub(super) fn digest_canonical<T: Serialize + ?Sized>(value: &T) -> Result<Sha256, CoordError> {
    encode_canonical(value).map(|bytes| Sha256::of(&bytes))
}

/// A coordination record: it has canonical `spawn-context-v1` bytes and,
pub trait Canonical: Serialize + DeserializeOwned {
    /// The canonical bytes, refused over [`RECORD_CAP`].
    fn encode(&self) -> Result<Vec<u8>, CoordError> {
        encode_canonical(self)
    }

    /// The record `bytes` encode, refused unless they are exactly its
    fn decode(bytes: &[u8]) -> Result<Self, CoordError> {
        within_cap(bytes.len())?;
        let json = bytes.strip_prefix(MAGIC).ok_or(CoordError::BadMagic)?;
        let record: Self =
            serde_json::from_slice(json).map_err(|error| CoordError::Parse(error.to_string()))?;
        if record.encode()? == bytes {
            Ok(record)
        } else {
            Err(CoordError::NotCanonical)
        }
    }

    /// `sha256:` over the canonical bytes.
    fn digest(&self) -> Result<Sha256, CoordError> {
        digest_canonical(self)
    }
}

fn within_cap(len: usize) -> Result<(), CoordError> {
    if len > RECORD_CAP {
        return Err(CoordError::TooLarge {
            what: "spawn-context-v1 record",
            len,
            cap: RECORD_CAP,
        });
    }
    Ok(())
}
