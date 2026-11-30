//! The episode replay from a checkpoint
//! ([`PostgresStore::replay_episodes_cached`]): the fold saved after the
//! last record read ([`ReplayState::checkpoint`]), so the next replay reads
//! only the records after it (`control_record_stream_after`) and folds them
//! on top ([`ReplayState::resume`]) instead of reading the whole stream.
//!
//! The checkpoint is a cache, never a truth. The caller keeps it where it
//! likes ([`ReplayCache`]; the CLI keeps it in the D6 store's `context`
//! namespace); a blob that is missing, damaged, of another stream or
//! format, or whose cursor record is no longer the one in the log, is set
//! aside and the whole stream is folded, so the answer never depends on it.
//! Its bytes are one header line,
//! `spawn-replay-cache-v2 <seq> <event> <payload> sha256:<hex>`, then the
//! stream's counts (one JSON line) and the replay checkpoint. `<seq>` is
//! the last record read (folded or skipped), `<event>` its event id and
//! `<payload>` the SHA-256 of its record's text ([`CURSOR`]; `0 -` for an
//! empty stream), and `<hex>` the SHA-256 of everything after the header:
//! the counts of the rows before the cursor are kept with the fold, so a
//! resumed replay's summary is the full one's.
//!
//! Before it resumes, the replay reads the record at `<seq>` again: a
//! database restored to an earlier point or recreated under the same name
//! has another record there, or none, and is replayed whole rather than
//! resumed over a log the checkpoint never read. A v1 blob, which holds no
//! cursor record, is refused the same way.

use serde_json::{Map, Value};
use spawn_core::control::{ReplayState, TaskEpisode};
use spawn_core::coord::Sha256;
use spawn_core::port::StoreError;

use crate::PostgresStore;
use crate::missions::episodes_summary;

/// Where a replay checkpoint is kept between replays, by the name of the
/// stream it was folded from.
pub trait ReplayCache {
    /// The bytes last saved for `stream`, if any are kept.
    fn load(&self, stream: &str) -> Option<Vec<u8>>;
    /// Keep `bytes` for `stream`, replacing what was kept.
    fn save(&self, stream: &str, bytes: &[u8]) -> Result<(), String>;
}

/// No cache: every replay folds the whole stream.
pub struct NoReplayCache;

impl ReplayCache for NoReplayCache {
    fn load(&self, _stream: &str) -> Option<Vec<u8>> {
        None
    }

    fn save(&self, _stream: &str, _bytes: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

/// How a cached replay came to its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayPath {
    /// No usable checkpoint (none kept, or refused, why): the whole stream
    /// was folded.
    Full(Option<String>),
    /// A checkpoint through `after` resumed, with `tail` records folded on
    /// top.
    Resumed {
        /// The last record the checkpoint read.
        after: i64,
        /// The records read after it.
        tail: usize,
    },
}

/// A replay's fold, the counts of the rows it read, and how it came to it.
type Replayed = (ReplayState, Value, ReplayPath);

/// The header line's prefix.
const HEADER: &str = "spawn-replay-cache-v2 ";

/// The control record at session seq `$1`: its event id and the SHA-256 of
/// its record's text, which a restored or recreated log does not repeat.
const CURSOR: &str = r"
select id, encode(sha256(convert_to(coalesce((kind -> 'detail' -> 'record')::text, ''),
                                    'UTF8')), 'hex')
  from spawn_events
 where session_id = 'session_control' and event_name = 'control.recorded'
   and session_seq = $1
 order by id limit 1";

/// The record a checkpoint read last: its session seq, event id and
/// payload digest; seq 0 for an empty stream, which has none.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cursor {
    seq: i64,
    event: i64,
    payload: String,
}

/// The payload field of an empty stream's cursor, which has no record.
const NO_PAYLOAD: &str = "-";

impl Cursor {
    fn empty() -> Self {
        Self {
            seq: 0,
            event: 0,
            payload: NO_PAYLOAD.to_string(),
        }
    }
}

/// The cache blob of a replay that read through `cursor` with `counts`.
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

/// The cursor, the counts and the checkpoint a cache blob holds, checked
/// against its digest; why not otherwise.
fn unwrap(bytes: &[u8]) -> Result<(Cursor, Value, &[u8]), String> {
    let newline = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or("no header line")?;
    let header = std::str::from_utf8(&bytes[..newline]).map_err(|_| "a header not UTF-8")?;
    let body = &bytes[newline + 1..];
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
        .position(|byte| *byte == b'\n')
        .ok_or("no counts line")?;
    let counts: Value =
        serde_json::from_slice(&body[..split]).map_err(|error| format!("counts: {error}"))?;
    Ok((cursor, counts, &body[split + 1..]))
}

/// The counts of a stream read in two parts, `before` then `after`: each
/// count summed, `by_kind` per kind, the cursor the later one's (else the
/// earlier one's).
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
        before["through_seq"].clone()
    } else {
        after["through_seq"].clone()
    };
    out.insert("through_seq".to_string(), through);
    Value::Object(out)
}

impl PostgresStore {
    /// The name of this database's control stream as a replay folds it:
    /// the database, the schema and the reading (`strict` or `compat`), so
    /// a checkpoint of one never resumes another.
    fn replay_stream(&self, strict: bool) -> Result<String, StoreError> {
        let place: String = self
            .query_one("select current_database() || '/' || current_schema()", &[])?
            .get(0);
        let reading = if strict { "strict" } else { "compat" };
        Ok(format!("postgres:{place}:session_control:{reading}"))
    }

    /// The control record at session seq `seq` as [`CURSOR`] reads it, if
    /// the log holds one there.
    fn cursor_at(&self, seq: i64) -> Result<Option<Cursor>, StoreError> {
        if seq == 0 {
            return Ok(Some(Cursor::empty()));
        }
        Ok(self.query(CURSOR, &[&seq])?.first().map(|row| Cursor {
            seq,
            event: row.get(0),
            payload: row.get(1),
        }))
    }

    /// The fold of the whole control stream and its counts: resumed from
    /// the checkpoint `cache` keeps when there is a usable one, else folded
    /// from the start; the new checkpoint is saved either way (a save that
    /// fails costs only the next replay's shortcut).
    pub fn replay_state_cached(
        &self,
        strict: bool,
        cache: &dyn ReplayCache,
    ) -> Result<Replayed, StoreError> {
        let stream = self.replay_stream(strict)?;
        let (state, counts, path) = match self.resumed(&stream, strict, cache)? {
            Ok(resumed) => resumed,
            Err(why) => {
                let (records, counts) = self.control_record_stream(strict)?;
                let mut state = ReplayState::default();
                state.apply_all(&records);
                (state, counts, ReplayPath::Full(why))
            }
        };
        let after = counts["through_seq"].as_i64().unwrap_or(0);
        let (_, checkpoint) = state.checkpoint(&stream);
        // The cache is never a truth: a save that fails, or a cursor record
        // gone between the read and now, is only a slower next replay.
        if let Some(cursor) = self.cursor_at(after)? {
            let _ = cache.save(&stream, &wrap(&cursor, &counts, &checkpoint));
        }
        Ok((state, counts, path))
    }

    /// The fold resumed from `cache`'s checkpoint of `stream`, or why none
    /// is usable (`None`: nothing kept).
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
        // The record the checkpoint read last must still be the log's at
        // that seq: a restored or recreated log is replayed whole.
        if self.cursor_at(cursor.seq)?.as_ref() != Some(&cursor) {
            return Ok(Err(Some(format!(
                "the log's record at seq {} is not the one the checkpoint read (event {}): \
                 restored or recreated",
                cursor.seq, cursor.event
            ))));
        }
        let after = cursor.seq;
        let (tail, tail_counts) = self.control_record_stream_after(strict, Some(after))?;
        match ReplayState::resume(stream, checkpoint, &tail) {
            Ok(state) => {
                let path = ReplayPath::Resumed {
                    after,
                    tail: tail.len(),
                };
                Ok(Ok((state, merge_counts(&before, &tail_counts), path)))
            }
            Err(error) => Ok(Err(Some(error.to_string()))),
        }
    }

    /// [`Self::replay_episodes`] through [`Self::replay_state_cached`]: the
    /// same episodes and summary, read from a checkpoint's tail when
    /// `cache` keeps a usable one.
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
}

#[cfg(test)]
mod tests;
