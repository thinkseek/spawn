//! Cached incremental episode replay from control-stream checkpoints.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use serde_json::{Map, Value};
use spawn_core::control::{ReplayState, TaskEpisode};
use spawn_core::coord::Sha256;
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::missions::episodes_summary;

/// Storage backend for replay checkpoints keyed by stream name.
pub trait ReplayCache {
    /// Load saved checkpoint bytes for `stream`.
    fn load(&self, stream: &str) -> Option<Vec<u8>>;
    /// Save checkpoint bytes for `stream`.
    fn save(&self, stream: &str, bytes: &[u8]) -> Result<(), String>;
}

/// In-process replay cache: the folded [`ReplayState`] per stream, advanced in
/// place by only the records past its cursor (no checkpoint bytes at all).
#[derive(Default)]
pub struct MemoryReplayCache(Mutex<BTreeMap<String, (Cursor, ReplayState, Value)>>);

impl MemoryReplayCache {
    /// An empty cache, usable as a `static`.
    pub const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
}

/// How a cached replay reached its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayPath {
    /// Folded the whole stream (with optional rejection reason).
    Full(Option<String>),
    /// Resumed from checkpoint through `after` with `tail` records folded.
    Resumed {
        /// Last session sequence in the checkpoint.
        after: i64,
        /// Count of tail records applied.
        tail: usize,
    },
}

type Replayed = (ReplayState, Value, ReplayPath);

const HEADER: &str = "spawn-replay-cache-v2 ";
const NO_PAYLOAD: &str = "-";

const CURSOR: &str = r"
select id, encode(sha256(convert_to(coalesce((kind -> 'detail' -> 'record')::text, ''), 'UTF8')), 'hex')
  from spawn_events
 where session_id = 'session_control' and event_name = 'control.recorded' and session_seq = $1
 order by id limit 1";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cursor {
    seq: i64,
    event: i64,
    payload: String,
}

impl Cursor {
    fn empty() -> Self {
        Self {
            seq: 0,
            event: 0,
            payload: NO_PAYLOAD.to_string(),
        }
    }
}

fn wrap(cursor: &Cursor, counts: &Value, checkpoint: &[u8]) -> Vec<u8> {
    let mut body = serde_json::to_vec(counts).expect("stream counts serialize");
    body.push(b'\n');
    body.extend_from_slice(checkpoint);
    let mut bytes = format!(
        "{HEADER}{} {} {} {}\n",
        cursor.seq,
        cursor.event,
        cursor.payload,
        Sha256::of(&body)
    )
    .into_bytes();
    bytes.extend_from_slice(&body);
    bytes
}

fn unwrap(bytes: &[u8]) -> Result<(Cursor, Value, &[u8]), String> {
    let nl = bytes
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("no header line")?;
    let header = std::str::from_utf8(&bytes[..nl]).map_err(|_| "a header not UTF-8")?;
    let body = &bytes[nl + 1..];
    let fields: Vec<&str> = header
        .strip_prefix(HEADER)
        .ok_or("not a spawn-replay-cache-v2 blob")?
        .split(' ')
        .collect();
    let [seq, event, payload, digest] = fields.as_slice() else {
        return Err("a header without its cursor record".to_string());
    };
    let cursor = Cursor {
        seq: seq.parse().map_err(|_| "a cursor that is not a seq")?,
        event: event
            .parse()
            .map_err(|_| "a cursor event that is not an id")?,
        payload: (*payload).to_string(),
    };
    if *digest != Sha256::of(body).to_string() {
        return Err("damaged: its body does not match its digest".to_string());
    }
    let split = body
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("no counts line")?;
    let counts: Value =
        serde_json::from_slice(&body[..split]).map_err(|e| format!("counts: {e}"))?;
    Ok((cursor, counts, &body[split + 1..]))
}

fn merge_counts(before: &Value, after: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "total_rows",
        "parsed_rows",
        "warnings",
        "unknown_variants",
        "parse_errors",
    ] {
        let sum = before[key].as_u64().unwrap_or(0) + after[key].as_u64().unwrap_or(0);
        out.insert(key.to_string(), Value::from(sum));
    }
    let mut by_kind = before["by_kind"].as_object().cloned().unwrap_or_default();
    for (kind, count) in after["by_kind"].as_object().into_iter().flatten() {
        let sum =
            by_kind.get(kind).and_then(Value::as_u64).unwrap_or(0) + count.as_u64().unwrap_or(0);
        by_kind.insert(kind.clone(), Value::from(sum));
    }
    out.insert("by_kind".to_string(), Value::Object(by_kind));
    let through = if after["through_seq"].is_null() {
        &before["through_seq"]
    } else {
        &after["through_seq"]
    };
    out.insert("through_seq".to_string(), through.clone());
    Value::Object(out)
}

impl PostgresStore {
    fn replay_stream(&self, strict: bool) -> Result<String, StoreError> {
        let place: String =
            self.query_scalar("select current_database() || '/' || current_schema()", &[])?;
        let reading = if strict { "strict" } else { "compat" };
        Ok(format!("postgres:{place}:session_control:{reading}"))
    }

    fn cursor_at(&self, seq: i64) -> Result<Option<Cursor>, StoreError> {
        if seq == 0 {
            return Ok(Some(Cursor::empty()));
        }
        Ok(self.query_opt(CURSOR, &[&seq])?.map(|row| Cursor {
            seq,
            event: row.get(0),
            payload: row.get(1),
        }))
    }

    /// Fold the control stream using `cache` when valid, saving a fresh checkpoint.
    pub fn replay_state_cached(
        &self,
        strict: bool,
        cache: &dyn ReplayCache,
    ) -> Result<Replayed, StoreError> {
        let stream = self.replay_stream(strict)?;
        let (state, counts, path) = match self.resumed(&stream, strict, cache)? {
            Ok(resumed) => resumed,
            Err(why) => {
                let mut state = ReplayState::default();
                let (_, counts) =
                    self.fold_control_record_stream_after(strict, None, &mut state)?;
                (state, counts, ReplayPath::Full(why))
            }
        };
        if matches!(path, ReplayPath::Resumed { tail: 0, .. }) {
            return Ok((state, counts, path));
        }
        if let Some(cursor) = self.cursor_after(&counts)? {
            let (_, checkpoint) = state.checkpoint(&stream);
            let _ = cache.save(&stream, &wrap(&cursor, &counts, &checkpoint));
        }
        Ok((state, counts, path))
    }

    fn cursor_after(&self, counts: &Value) -> Result<Option<Cursor>, StoreError> {
        self.cursor_at(counts["through_seq"].as_i64().unwrap_or(0))
    }

    fn resumed(
        &self,
        stream: &str,
        strict: bool,
        cache: &dyn ReplayCache,
    ) -> Result<Result<Replayed, Option<String>>, StoreError> {
        let Some(blob) = cache.load(stream) else {
            return Ok(Err(None));
        };
        let (cursor, before, checkpoint) = match unwrap(&blob) {
            Ok(parts) => parts,
            Err(why) => return Ok(Err(Some(why))),
        };
        if self.cursor_at(cursor.seq)?.as_ref() != Some(&cursor) {
            return Ok(Err(Some(format!(
                "the log's record at seq {} is not the one the checkpoint read (event {}): restored or recreated",
                cursor.seq, cursor.event
            ))));
        }
        let after = cursor.seq;
        let mut state = match ReplayState::load_checkpoint(stream, checkpoint) {
            Ok(state) => state,
            Err(error) => return Ok(Err(Some(error.to_string()))),
        };
        if after < state.through_seq() {
            return Ok(Err(Some(
                spawn_core::control::ReplayCheckpointError::TailOverlaps {
                    through_seq: state.through_seq(),
                    seq: after,
                }
                .to_string(),
            )));
        }
        let (parsed_tail, tail_counts) =
            self.fold_control_record_stream_after(strict, Some(after), &mut state)?;
        Ok(Ok((
            state,
            merge_counts(&before, &tail_counts),
            ReplayPath::Resumed {
                after,
                tail: parsed_tail,
            },
        )))
    }

    /// Replay task episodes and summary through [`Self::replay_state_cached`].
    pub fn replay_episodes_cached(
        &self,
        mission_id: Option<i64>,
        strict: bool,
        cache: &dyn ReplayCache,
    ) -> Result<(Vec<TaskEpisode>, Value, ReplayPath), StoreError> {
        let (state, counts, path) = self.replay_state_cached(strict, cache)?;
        let (episodes, summary) = episodes_summary(state.into_episodes(), mission_id, &counts);
        Ok((episodes, summary, path))
    }

    /// [`Self::replay_episodes`] through `cache`: a cursor still in the log
    /// folds only the records past it (none: no stream read at all); a cursor
    /// the log no longer holds (reset or restored) refolds the whole stream.
    pub fn replay_episodes_in_memory(
        &self,
        mission_id: Option<i64>,
        strict: bool,
        cache: &MemoryReplayCache,
    ) -> Result<(Vec<TaskEpisode>, Value), StoreError> {
        let stream = self.replay_stream(strict)?;
        let mut held = cache.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (after, mut state, before) = match held.remove(&stream) {
            Some((cursor, state, counts))
                if self.cursor_at(cursor.seq)?.as_ref() == Some(&cursor) =>
            {
                (Some(cursor), state, counts)
            }
            _ => (None, ReplayState::default(), Value::Null),
        };
        let (_, tail_counts) = self.fold_control_record_stream_after(
            strict,
            after.as_ref().map(|c| c.seq),
            &mut state,
        )?;
        let (cursor, counts) = match after {
            Some(cursor) if tail_counts["through_seq"].is_null() => (Some(cursor), before),
            _ => {
                let counts = merge_counts(&before, &tail_counts);
                (self.cursor_after(&counts)?, counts)
            }
        };
        let replayed = episodes_summary(state.episodes_for(mission_id), None, &counts);
        if let Some(cursor) = cursor {
            held.insert(stream, (cursor, state, counts));
        }
        Ok(replayed)
    }
}

#[cfg(test)]
mod tests;
