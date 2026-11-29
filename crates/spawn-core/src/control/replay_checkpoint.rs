//! Checkpoints of the replay ([`ReplayState::checkpoint`],
//! [`ReplayState::resume`]): the fold saved after some record, so a reader
//! folds only the records after it instead of the whole stream.
//!
//! A checkpoint is a cache, never a truth: a missing, damaged or foreign
//! one is refused with a [`ReplayCheckpointError`], and the caller folds
//! the whole stream instead. Its bytes are one header line,
//! `spawn-replay-v1 sha256:<hex>`, then compact JSON (maps in key order, no
//! floats) naming the stream it was folded from and the state, where
//! `<hex>` is the SHA-256 of that JSON: one state of one stream has one
//! encoding, any change to the bytes is caught before anything is folded
//! on top of them, and a checkpoint of one stream never resumes another.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::record::ControlRecord;
use super::replay_state::ReplayState;
use crate::node_proto::codec::sha256_hex;

/// The header line's prefix: the format and its version, then the body's
/// digest.
const HEADER: &[u8] = b"spawn-replay-v1 sha256:";

/// A checkpoint's body as written: the stream, then the state.
#[derive(Serialize)]
struct SavedBody<'a> {
    stream: &'a str,
    state: &'a ReplayState,
}

/// A checkpoint's body as read back.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadedBody {
    stream: String,
    state: ReplayState,
}

/// Why checkpoint bytes, or the tail given with them, are refused. Every
/// refusal means "fold the whole stream instead".
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReplayCheckpointError {
    /// The bytes do not start with a `spawn-replay-v1` header line: not a
    /// checkpoint, or one of another version.
    #[error("not a spawn-replay-v1 checkpoint: no header line")]
    BadHeader,
    /// The body is not the one the header's digest names: damaged bytes.
    #[error("replay checkpoint damaged: its body does not match its digest")]
    DigestMismatch,
    /// The body matches its digest but is not a replay state (written by
    /// another build of the state).
    #[error("replay checkpoint body refused: {0}")]
    Body(String),
    /// An intact checkpoint of another stream than the one resumed.
    #[error("replay checkpoint of stream {actual:?}, not of {expected:?}")]
    WrongStream {
        /// The stream resumed.
        expected: String,
        /// The stream the checkpoint was folded from.
        actual: String,
    },
    /// A tail record the checkpoint already folded: its seq is not after
    /// the checkpoint's.
    #[error("tail record at seq {seq} is not after the checkpoint's seq {through_seq}")]
    TailOverlaps {
        /// The last seq the checkpoint folded.
        through_seq: i64,
        /// The overlapping tail record's seq.
        seq: i64,
    },
}

impl ReplayState {
    /// The highest seq folded (0 before any record) and the checkpoint
    /// bytes of the state, folded from `stream` (whatever names the
    /// stream to its reader: a database and schema, a file). Deterministic:
    /// equal states of one stream give equal bytes.
    pub fn checkpoint(&self, stream: &str) -> (i64, Vec<u8>) {
        let body = serde_json::to_vec(&SavedBody {
            stream,
            state: self,
        })
        .expect("the replay state serializes: integer and string keys, no floats");
        let mut bytes = HEADER.to_vec();
        bytes.extend_from_slice(sha256_hex(&body).as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(&body);
        (self.through_seq, bytes)
    }

    /// The state `bytes` saved from `stream`, with `tail` folded on top of
    /// it: the records of `stream` after the checkpoint's seq, in stream
    /// order. Folding a stream's first records, checkpointing and resuming
    /// with the rest gives the state folding the whole stream gives.
    /// Refused, so the caller folds the whole stream instead, when the
    /// bytes are not an intact checkpoint, are one of another stream, or a
    /// tail record is not after its seq.
    pub fn resume(
        stream: &str,
        bytes: &[u8],
        tail: &[(i64, i64, ControlRecord)],
    ) -> Result<Self, ReplayCheckpointError> {
        let loaded = Self::decode(bytes)?;
        if loaded.stream != stream {
            return Err(ReplayCheckpointError::WrongStream {
                expected: stream.to_string(),
                actual: loaded.stream,
            });
        }
        let mut state = loaded.state;
        if let Some((seq, _, _)) = tail.iter().find(|(seq, _, _)| *seq <= state.through_seq) {
            return Err(ReplayCheckpointError::TailOverlaps {
                through_seq: state.through_seq,
                seq: *seq,
            });
        }
        state.apply_all(tail);
        Ok(state)
    }

    /// The stream and state checkpoint `bytes` hold, checked against their
    /// digest.
    fn decode(bytes: &[u8]) -> Result<LoadedBody, ReplayCheckpointError> {
        let newline = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .ok_or(ReplayCheckpointError::BadHeader)?;
        let (header, body) = (&bytes[..newline], &bytes[newline + 1..]);
        let digest = header
            .strip_prefix(HEADER)
            .ok_or(ReplayCheckpointError::BadHeader)?;
        if digest != sha256_hex(body).as_bytes() {
            return Err(ReplayCheckpointError::DigestMismatch);
        }
        serde_json::from_slice(body).map_err(|error| ReplayCheckpointError::Body(error.to_string()))
    }
}
