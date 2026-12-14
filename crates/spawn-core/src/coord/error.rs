//! Why a coordination value, or the bytes that carry it, is refused.

/// Why a coordination value or its `spawn-context-v1` bytes are refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoordError {
    /// More bytes than the cap of what was measured.
    #[error("{what} is {len} bytes, over its {cap}-byte cap")]
    TooLarge {
        /// What was measured: a record, a text, a path.
        what: &'static str,
        /// Its size in bytes.
        len: usize,
        /// The most it may take.
        cap: usize,
    },
    /// A value its type does not allow.
    #[error("{what} refused: {reason}")]
    Invalid {
        /// The kind of value: a text, a list, a repository path, a digest.
        what: &'static str,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// Bytes that do not start with the `spawn-context-v1` magic line.
    #[error("not spawn-context-v1 bytes: the magic line is missing")]
    BadMagic,
    /// JSON the record's type refuses: an unknown field, `null`, a float, a
    #[error("spawn-context-v1 JSON refused: {0}")]
    Parse(String),
    /// Bytes that parse, but are not the canonical encoding of the value
    #[error("spawn-context-v1 bytes are not canonical")]
    NotCanonical,
}
