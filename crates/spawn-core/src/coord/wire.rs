//! `spawn-context-v1`: the one byte form of every coordination record.
//!
//! A record's bytes are [`MAGIC`] followed by compact JSON: fields in
//! declaration order, sets sorted and deduplicated, no floats, no `null`
//! (absence is always an enum variant), snake_case `"type"` tags. Its
//! address is `sha256:` over those bytes, so the copy the control log holds
//! inline and the copy the CAS (`NS_CONTEXT`) serves are one object.
//!
//! Decoding is strict: over [`RECORD_CAP`], a missing magic line, unknown
//! fields, `null`, floats and out-of-bounds values are refused, and so are
//! bytes that parse but are not the canonical encoding of what they parse
//! to. One value has one encoding, so one value has one digest, and anyone
//! holding the record can check a digest by recomputing it.

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::digest::Sha256;
use super::error::CoordError;

/// The first line of every `spawn-context-v1` record.
pub const MAGIC: &[u8] = b"spawn-context-v1\n";

/// Most bytes a record's encoding may take, magic line included: 64 KiB,
/// the node spec's precedent (`docs/node-protocol-v1.md` §3.3).
pub const RECORD_CAP: usize = 64 * 1024;

/// Most bytes of a decision's text: 2 KiB.
pub const DECISION_CAP: usize = 2 * 1024;

/// Most bytes of a rendered wake, the coordinator view or bundle delta typed
/// into a session when it starts or after a compaction: 12 KiB.
pub const WAKE_CAP: usize = 12 * 1024;

/// A coordination record: it has canonical `spawn-context-v1` bytes and,
/// through them, a digest. Only the record kinds implement it; the values
/// they are built from (texts, paths, digests) are not records.
pub trait Canonical: Serialize + DeserializeOwned {
    /// The canonical bytes, refused over [`RECORD_CAP`].
    fn encode(&self) -> Result<Vec<u8>, CoordError> {
        let mut bytes = MAGIC.to_vec();
        serde_json::to_writer(&mut bytes, self)
            .expect("records serialize: no maps, no floats, every field infallible");
        within_cap(bytes.len())?;
        Ok(bytes)
    }

    /// The record `bytes` encode, refused unless they are exactly its
    /// canonical encoding.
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
        self.encode().map(|bytes| Sha256::of(&bytes))
    }
}

/// Refuses an encoding over [`RECORD_CAP`], before anything parses it.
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
