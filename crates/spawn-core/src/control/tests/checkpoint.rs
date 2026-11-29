#![cfg(test)]

//! Replay checkpoints: resuming the checkpoint of any prefix with the rest
//! of the stream is the whole replay, byte for byte, and every damaged,
//! truncated, foreign, other-stream or overlapping input is refused so the
//! caller folds the whole stream instead.

use super::coord_records::coord_stream;
use super::{ControlRecord, gated_mission_stream};
use crate::control::{ReplayCheckpointError, ReplayState, replay_task_episodes};
use crate::node_proto::codec::sha256_hex;

/// The stream every checkpoint here is folded from and resumed on.
const STREAM: &str = "spawn/session_control";

/// The gated mission's stream, then the coordination stream after it.
fn joined_stream() -> Vec<(i64, i64, ControlRecord)> {
    let gated = gated_mission_stream();
    let offset = gated.last().map_or(0, |(seq, _, _)| *seq);
    gated
        .into_iter()
        .chain(
            coord_stream()
                .into_iter()
                .map(|(seq, at_ms, record)| (seq + offset, at_ms + 1_000, record)),
        )
        .collect()
}

fn streams() -> [Vec<(i64, i64, ControlRecord)>; 3] {
    [gated_mission_stream(), coord_stream(), joined_stream()]
}

fn folded(records: &[(i64, i64, ControlRecord)]) -> ReplayState {
    let mut state = ReplayState::default();
    state.apply_all(records);
    state
}

#[test]
fn resuming_the_checkpoint_of_every_prefix_is_the_whole_replay() {
    for records in streams() {
        let whole = folded(&records);
        let expected = replay_task_episodes(&records);
        assert_eq!(whole.clone().into_episodes(), expected);
        assert!(!expected.is_empty());
        for k in 0..=records.len() {
            let (through, bytes) = folded(&records[..k]).checkpoint(STREAM);
            let last = k.checked_sub(1).map_or(0, |at| records[at].0);
            assert_eq!(through, last, "prefix {k}");
            let resumed = ReplayState::resume(STREAM, &bytes, &records[k..]).expect("resume");
            assert_eq!(resumed, whole, "prefix {k}");
            assert_eq!(
                resumed.checkpoint(STREAM),
                whole.checkpoint(STREAM),
                "prefix {k}"
            );
            assert_eq!(resumed.into_episodes(), expected, "prefix {k}");
        }
    }
}

#[test]
fn equal_states_give_equal_checkpoint_bytes() {
    let records = joined_stream();
    let (through, bytes) = folded(&records).checkpoint(STREAM);
    assert_eq!(
        folded(&records).checkpoint(STREAM),
        (through, bytes.clone())
    );
    assert_eq!(through, records.last().expect("records").0);
    let header = format!(
        "spawn-replay-v1 sha256:{}\n",
        sha256_hex(&bytes[bytes.iter().position(|b| *b == b'\n').expect("header") + 1..])
    );
    assert!(bytes.starts_with(header.as_bytes()));
    assert_eq!(ReplayState::default().checkpoint(STREAM).0, 0);
}

#[test]
fn every_damaged_or_truncated_checkpoint_is_refused() {
    let (_, bytes) = folded(&coord_stream()).checkpoint(STREAM);
    for at in 0..bytes.len() {
        for bit in [0x01_u8, 0x20, 0x80] {
            let mut damaged = bytes.clone();
            damaged[at] ^= bit;
            assert!(
                ReplayState::resume(STREAM, &damaged, &[]).is_err(),
                "byte {at} flipped by {bit:#04x} was taken"
            );
        }
        assert!(
            ReplayState::resume(STREAM, &bytes[..at], &[]).is_err(),
            "cut at {at} was taken"
        );
    }
    assert!(ReplayState::resume(STREAM, &bytes, &[]).is_ok());
}

#[test]
fn foreign_bytes_are_refused_for_what_they_are() {
    let (_, bytes) = folded(&coord_stream()).checkpoint(STREAM);
    assert_eq!(
        ReplayState::resume(STREAM, b"", &[]),
        Err(ReplayCheckpointError::BadHeader)
    );
    let other_version = [
        b"spawn-replay-v2".as_slice(),
        &bytes[b"spawn-replay-v1".len()..],
    ]
    .concat();
    assert_eq!(
        ReplayState::resume(STREAM, &other_version, &[]),
        Err(ReplayCheckpointError::BadHeader)
    );
    let mut damaged = bytes;
    let last = damaged.len() - 1;
    damaged[last] ^= 0x01;
    assert_eq!(
        ReplayState::resume(STREAM, &damaged, &[]),
        Err(ReplayCheckpointError::DigestMismatch)
    );
    for body in [
        b"{\"through_seq\":3}".as_slice(),
        b"{\"stream\":\"spawn/session_control\",\"state\":{\"through_seq\":3}}",
    ] {
        let not_a_state = [
            format!("spawn-replay-v1 sha256:{}\n", sha256_hex(body)).as_bytes(),
            body,
        ]
        .concat();
        assert!(matches!(
            ReplayState::resume(STREAM, &not_a_state, &[]),
            Err(ReplayCheckpointError::Body(_))
        ));
    }
}

#[test]
fn a_checkpoint_of_one_stream_never_resumes_another() {
    let (origin, other) = ("db-a/session_control", "db-b/session_control");
    let records = coord_stream();
    let k = 5;
    let (_, bytes) = folded(&records[..k]).checkpoint(origin);
    assert_eq!(
        ReplayState::resume(other, &bytes, &records[k..]),
        Err(ReplayCheckpointError::WrongStream {
            expected: other.to_string(),
            actual: origin.to_string(),
        })
    );
    assert_ne!(
        bytes,
        folded(&records[..k]).checkpoint(other).1,
        "the stream is part of the hashed bytes"
    );
    assert_eq!(
        ReplayState::resume(origin, &bytes, &records[k..]).expect("resume"),
        folded(&records)
    );
}

#[test]
fn a_tail_the_checkpoint_already_folded_is_refused() {
    let records = coord_stream();
    let k = 5;
    let (through, bytes) = folded(&records[..k]).checkpoint(STREAM);
    assert_eq!(through, records[k - 1].0);
    assert_eq!(
        ReplayState::resume(STREAM, &bytes, &records[k - 1..]),
        Err(ReplayCheckpointError::TailOverlaps {
            through_seq: through,
            seq: through,
        })
    );
    assert_eq!(
        ReplayState::resume(STREAM, &bytes, &records[k..]).expect("resume"),
        folded(&records)
    );
}
