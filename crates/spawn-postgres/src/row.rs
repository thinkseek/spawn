//! Shared column decoders and parameter conversions for PostgreSQL rows.

use std::collections::BTreeSet;
use std::sync::Mutex;

use postgres::Row;
use spawn_core::event::{EventKind, EventRecord, GlobalPosition, NewEvent, SessionSeq, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId};
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;

pub(crate) fn corrupt(error: impl std::fmt::Display) -> StoreError {
    StoreError::Corrupt(error.to_string())
}

pub(crate) fn get<'a, T: postgres::types::FromSql<'a>>(
    row: &'a Row,
    index: usize,
) -> Result<T, StoreError> {
    row.try_get(index).map_err(corrupt)
}

pub(crate) fn json<T: serde::de::DeserializeOwned>(
    row: &Row,
    index: usize,
) -> Result<T, StoreError> {
    serde_json::from_value(get::<serde_json::Value>(row, index)?).map_err(corrupt)
}

pub(crate) fn bigint(value: impl TryInto<i64>) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

pub(crate) fn session_seq(row: &Row, column: &str) -> SessionSeq {
    SessionSeq(row.get::<_, i64>(column).unsigned_abs())
}

pub(crate) fn global_position(row: &Row, column: &str) -> GlobalPosition {
    GlobalPosition(row.get::<_, i64>(column).unsigned_abs())
}

pub(crate) fn command_id(row: &Row, column: &str) -> CommandId {
    CommandId(row.get::<_, i64>(column).unsigned_abs())
}

pub(crate) fn agent_id(row: &Row, column: &str) -> Result<AgentId, StoreError> {
    AgentId::new(row.get::<_, String>(column)).map_err(corrupt)
}

pub(crate) fn session_id(row: &Row, column: &str) -> Result<SessionId, StoreError> {
    SessionId::new(row.get::<_, String>(column)).map_err(corrupt)
}

pub(crate) fn execution_id(row: &Row) -> Result<Option<ExecutionId>, StoreError> {
    row.get::<_, Option<String>>("execution_id")
        .map(ExecutionId::new)
        .transpose()
        .map_err(corrupt)
}

static SKIPPED_SOURCES: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static SKIPPED_EVENT_KINDS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Event names retired from [`EventKind`] that may still exist in historical logs.
pub const RETIRED_EVENTS: &[&str] = &[
    "session.native_ended",
    "notice.typed",
    "notice.received",
    "notification.received",
];

fn warn_once(seen: &Mutex<BTreeSet<String>>, key: &str, label: &str, pos: i64) {
    if seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.to_string())
    {
        eprintln!(
            "spawn: skipping {label} {key}, which this build does not read (the first at position {pos})"
        );
    }
}

fn is_valid_dotted_event_name(name: &str) -> bool {
    let mut segments = 0usize;
    for seg in name.split('.') {
        if seg.is_empty()
            || !seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return false;
        }
        segments += 1;
    }
    segments >= 2
}

fn decode_event_kind(
    kind_value: &serde_json::Value,
    position: i64,
) -> Result<Option<EventKind>, StoreError> {
    match serde_json::from_value::<EventKind>(kind_value.clone()) {
        Ok(kind) => Ok(Some(kind)),
        Err(err) => {
            if let Some(name) = kind_value
                .as_object()
                .and_then(|o| o.get("name"))
                .and_then(serde_json::Value::as_str)
                && err
                    .to_string()
                    .starts_with(&format!("unknown variant `{name}`, "))
                && is_valid_dotted_event_name(name)
                && !EventKind::is_known_name(name)
            {
                warn_once(&SKIPPED_EVENT_KINDS, name, "unknown event kind", position);
                return Ok(None);
            }
            Err(corrupt(err))
        }
    }
}

pub(crate) fn event_record(row: &Row) -> Result<Option<EventRecord>, StoreError> {
    let position_raw: i64 = row.get("id");
    let text: String = row.get("source");
    let Some(source) = Source::parse(&text) else {
        warn_once(&SKIPPED_SOURCES, &text, "events from source", position_raw);
        return Ok(None);
    };
    let kind_value: serde_json::Value = row.try_get("kind").map_err(corrupt)?;
    let Some(kind) = decode_event_kind(&kind_value, position_raw)? else {
        return Ok(None);
    };
    Ok(Some(EventRecord {
        position: global_position(row, "id"),
        session_seq: session_seq(row, "session_seq"),
        recorded_at: Timestamp(row.get("recorded_at_ms")),
        event: NewEvent {
            agent_id: agent_id(row, "agent_id")?,
            session_id: session_id(row, "session_id")?,
            execution_id: execution_id(row)?,
            source,
            source_event_id: row.get("source_event_id"),
            kind,
        },
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use spawn_core::event::EventKind;
    use spawn_core::port::StoreError;

    use super::{RETIRED_EVENTS, decode_event_kind, is_valid_dotted_event_name};

    #[test]
    fn valid_dotted_event_name_checks_segments_and_ascii() {
        for good in ["future.v99_event", "a.b", "a.b.c_1", "session.native_ended"] {
            assert!(is_valid_dotted_event_name(good), "{good}");
        }
        for bad in [
            "",
            "nodot",
            ".leading",
            "trailing.",
            "a..b",
            "Future.Event",
            "bad-name.event",
            "BAD NAME!",
            "future.event!",
        ] {
            assert!(!is_valid_dotted_event_name(bad), "{bad}");
        }
    }

    #[test]
    fn decode_event_kind_tolerates_unknown_dotted_and_fails_closed_on_corrupt() {
        assert!(
            decode_event_kind(
                &json!({"name": "future.row_unit_event", "detail": {"k": 1}}),
                42
            )
            .unwrap()
            .is_none()
        );
        for retired in RETIRED_EVENTS {
            assert!(
                decode_event_kind(&json!({"name": retired, "detail": {}}), 42)
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(
            decode_event_kind(&json!({"name": "message.received"}), 43).unwrap(),
            Some(EventKind::MessageReceived {})
        );
        assert_eq!(
            decode_event_kind(&json!({"name": "grading.recorded", "detail": {"record": {"type": "preset.created"}}}), 43)
                .unwrap()
                .unwrap()
                .wire_name(),
            "grading.recorded"
        );
        for bad in [
            json!(42),
            json!(["message.received"]),
            json!("message.received"),
            json!(null),
            json!({"detail": {}}),
            json!({"name": 123, "detail": {}}),
            json!({"name": ""}),
            json!({"name": "nodot"}),
            json!({"name": ".leading"}),
            json!({"name": "trailing."}),
            json!({"name": "a..b"}),
            json!({"name": "BAD NAME!"}),
            json!({"name": "message.typed", "detail": {"command_id": "not-a-number"}}),
            json!({"name": "tool.started", "detail": {}}),
            json!({"name": "grading.recorded", "detail": {}}),
            json!({"name": "job.started", "detail": {"job_id": "j1", "kind": "bogus_kind"}}),
            json!({"name": "job.started", "detail": {"job_id": "j1", "kind": "job.started"}}),
        ] {
            assert!(
                matches!(decode_event_kind(&bad, 44), Err(StoreError::Corrupt(_))),
                "{bad}"
            );
        }
    }
}
