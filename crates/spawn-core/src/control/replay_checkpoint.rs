//! Checkpoints of the replay ([`ReplayState::checkpoint`],

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::record::ControlRecord;
use super::replay_state::ReplayState;
use crate::node_proto::codec::sha256_hex;

const HEADER: &[u8] = b"spawn-replay-v1 sha256:";

#[derive(Serialize)]
struct SavedBody<'a> {
    stream: &'a str,
    state: &'a ReplayState,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadedBody {
    stream: String,
    state: ReplayState,
}

/// Why checkpoint bytes, or the tail given with them, are refused. Every
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ReplayCheckpointError {
    /// The bytes do not start with a `spawn-replay-v1` header line: not a
    #[error("not a spawn-replay-v1 checkpoint: no header line")]
    BadHeader,
    /// The body is not the one the header's digest names: damaged bytes.
    #[error("replay checkpoint damaged: its body does not match its digest")]
    DigestMismatch,
    /// The body matches its digest but is not a replay state (written by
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

    /// Decode and verify checkpoint `bytes` for `stream` without reading a tail.
    pub fn load_checkpoint(stream: &str, bytes: &[u8]) -> Result<Self, ReplayCheckpointError> {
        let loaded = Self::decode(bytes)?;
        if loaded.stream != stream {
            return Err(ReplayCheckpointError::WrongStream {
                expected: stream.to_string(),
                actual: loaded.stream,
            });
        }
        Ok(loaded.state)
    }

    /// The state `bytes` saved from `stream`, with `tail` folded on top of
    pub fn resume(
        stream: &str,
        bytes: &[u8],
        tail: &[(i64, i64, ControlRecord)],
    ) -> Result<Self, ReplayCheckpointError> {
        let mut state = Self::load_checkpoint(stream, bytes)?;
        if let Some((seq, _, _)) = tail.iter().find(|(seq, _, _)| *seq <= state.through_seq) {
            return Err(ReplayCheckpointError::TailOverlaps {
                through_seq: state.through_seq,
                seq: *seq,
            });
        }
        state.apply_all(tail);
        Ok(state)
    }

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
