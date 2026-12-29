//! `GET /ipc/v1/events` NDJSON upstream stream and UDS `GET /api/stream` SSE fallback.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::event::GlobalPosition;
use spawn_core::port::StoreError;
use spawn_core::time::Timestamp;
use spawn_postgres::{LogEntry, PostgresStore};

use super::http::{MAX_IPC_BODY_BYTES, write_json_error};
use super::{IpcState, WRITE_TIMEOUT};
use crate::serve::auth_token::{Clocks, StreamDeadline, StreamWindow, stream_window};
use crate::serve::stream::{
    CLIENT_BUFFER, Frame, PROBE, PROBE_FRAME, REPLAY_MAX, SSE_SLOTS, Subscription, cursor,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const POLL_WAIT: Duration = Duration::from_millis(500);
pub(super) struct StreamSlot;

impl Drop for StreamSlot {
    fn drop(&mut self) {
        IPC_STREAM_SLOTS.fetch_sub(1, Ordering::AcqRel);
    }
}

static IPC_STREAM_SLOTS: AtomicUsize = AtomicUsize::new(0);

fn deadline_expired(deadline: StreamDeadline) -> bool {
    stream_window(deadline, Clocks::now()) == StreamWindow::Expired
}

fn bounded_wait(deadline: StreamDeadline, max: Duration) -> Option<Duration> {
    match stream_window(deadline, Clocks::now()) {
        StreamWindow::Expired => None,
        StreamWindow::Unbounded => Some(max),
        StreamWindow::Remaining(left) => Some(max.min(left)),
    }
}

pub(super) fn acquire_stream_slot(stream: &mut UnixStream) -> Option<StreamSlot> {
    let outcome = IPC_STREAM_SLOTS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        (n < SSE_SLOTS).then_some(n + 1)
    });
    if outcome.is_ok() {
        return Some(StreamSlot);
    }
    let _ = write_json_error(stream, 503, "busy", "busy: too many streams at once", true);
    None
}

pub(super) struct EventTimedWriter {
    chunks: SyncSender<Vec<u8>>,
    done: mpsc::Receiver<std::io::Result<()>>,
    timeout: Duration,
}

impl EventTimedWriter {
    pub(super) fn new(mut stream: UnixStream, timeout: Duration) -> Self {
        let _ = stream.set_write_timeout(Some(timeout));
        let (chunks, take) = mpsc::sync_channel::<Vec<u8>>(CLIENT_BUFFER);
        let (report, done) = mpsc::sync_channel(CLIENT_BUFFER);
        let _ = std::thread::Builder::new()
            .name("ipc-stream-write".to_string())
            .spawn(move || {
                for chunk in take {
                    let res = stream.write_all(&chunk).and_then(|()| stream.flush());
                    let err = res.is_err();
                    if report.send(res).is_err() || err {
                        return;
                    }
                }
            });
        Self {
            chunks,
            done,
            timeout,
        }
    }

    fn emit_line(&mut self, line: &str) -> Result<(), EmitError> {
        if line.len() > MAX_IPC_BODY_BYTES {
            return Err(EmitError::Oversize);
        }
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        self.send_bytes(bytes)
    }

    fn emit_owned(&mut self, bytes: Vec<u8>) -> Result<(), EmitError> {
        self.send_bytes(bytes)
    }

    fn emit_or_resync(&mut self, line: &str, after_id: Option<u64>) -> bool {
        match self.emit_line(line) {
            Ok(()) => true,
            Err(err) => {
                if matches!(err, EmitError::SlowConsumer | EmitError::Oversize) {
                    let _ = self.emit_line(&resync_line("slow_consumer", after_id, None, None));
                }
                false
            }
        }
    }

    fn emit_raw(&mut self, bytes: &[u8]) -> Result<(), EmitError> {
        self.send_bytes(bytes.to_vec())
    }

    fn send_bytes(&mut self, bytes: Vec<u8>) -> Result<(), EmitError> {
        match self.chunks.try_send(bytes) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(EmitError::SlowConsumer),
            Err(TrySendError::Disconnected(_)) => return Err(EmitError::Io),
        }
        match self.done.recv_timeout(self.timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                Err(EmitError::SlowConsumer)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum EmitError {
    SlowConsumer,
    Oversize,
    Io,
}

#[derive(Debug, Clone, Copy)]
enum StartCursor {
    Live,
    After { id: u64, ts_ms: Option<i64> },
    Tail(usize),
}

fn parse_events_query(query: &str) -> Result<StartCursor, String> {
    let after = crate::serve::parameter(query, "after");
    let tail = crate::serve::parameter(query, "tail");
    if after.is_some() && tail.is_some() {
        return Err("specify either after or tail, not both".to_string());
    }
    if let Some(after_raw) = after {
        let id = after_raw
            .parse::<u64>()
            .map_err(|_| format!("invalid after cursor {after_raw:?}"))?;
        let ts_ms = crate::serve::parameter(query, "after_ts")
            .map(|raw| {
                raw.parse::<i64>()
                    .map_err(|_| format!("invalid after_ts cursor {raw:?}"))
            })
            .transpose()?;
        return Ok(StartCursor::After { id, ts_ms });
    }
    if let Some(tail_raw) = tail {
        let count = tail_raw
            .parse::<usize>()
            .map_err(|_| format!("invalid tail count {tail_raw:?}"))?;
        if count > REPLAY_MAX {
            return Err(format!("tail exceeds max replay window ({REPLAY_MAX})"));
        }
        return Ok(StartCursor::Tail(count));
    }
    Ok(StartCursor::Live)
}

pub(super) fn latest_cursor(store: &PostgresStore) -> Result<(u64, i64), StoreError> {
    let latest_pos = store.position_before(Timestamp(i64::MAX))?;
    let recorded_at_ms = if latest_pos.0 == 0 {
        0
    } else {
        store
            .log_after(GlobalPosition(latest_pos.0.saturating_sub(1)), 1)?
            .last()
            .map_or(0, |entry| entry.recorded_at.0)
    };
    Ok((latest_pos.0, recorded_at_ms))
}

fn event_line(entry: &LogEntry) -> String {
    json!({
        "type": "event", "id": entry.position.0, "agent_id": entry.agent_id,
        "session_id": entry.session_id, "execution_id": entry.execution_id,
        "source": entry.source, "event_name": entry.event_name,
        "detail": entry.detail, "recorded_at_ms": entry.recorded_at.0,
    })
    .to_string()
}

fn resync_line(
    reason: &str,
    after_id: Option<u64>,
    latest_id: Option<u64>,
    recorded_at_ms: Option<i64>,
) -> String {
    json!({
        "type": "resync", "reason": reason, "after_id": after_id,
        "latest_id": latest_id, "recorded_at_ms": recorded_at_ms,
    })
    .to_string()
}

fn append_entries(
    entries: &[LogEntry],
    pending: &mut Vec<String>,
    cursor_id: &mut u64,
    cursor_ts: &mut i64,
) -> usize {
    pending.reserve(entries.len());
    for entry in entries {
        *cursor_id = entry.position.0;
        *cursor_ts = entry.recorded_at.0;
        pending.push(event_line(entry));
    }
    entries.len()
}

fn collect_ndjson_catchup(
    store: &PostgresStore,
    start: StartCursor,
    latest_id: u64,
    latest_ts: i64,
) -> Result<(Vec<String>, u64, i64, usize), StoreError> {
    let mut pending = Vec::new();
    let mut cursor_id = latest_id;
    let mut cursor_ts = latest_ts;
    let mut replayed = 0;

    match start {
        StartCursor::Tail(n) if n > 0 && latest_id > 0 => {
            let start_pos = latest_id.saturating_sub(u64::try_from(n).unwrap_or(u64::MAX));
            let entries = store.log_after(GlobalPosition(start_pos), n)?;
            replayed = append_entries(&entries, &mut pending, &mut cursor_id, &mut cursor_ts);
        }
        StartCursor::Live | StartCursor::Tail(_) => {}
        StartCursor::After { id, ts_ms } => {
            let resync = |reason| resync_line(reason, Some(id), Some(latest_id), Some(latest_ts));
            if id > latest_id {
                pending.push(resync("cursor_ahead"));
            } else if ts_ms.is_some_and(|asked| asked > latest_ts && latest_id > 0) {
                pending.push(resync("stream_reset"));
            } else {
                let entries = store.log_after(GlobalPosition(id), REPLAY_MAX + 1)?;
                if entries.len() > REPLAY_MAX {
                    pending.push(resync("behind"));
                } else {
                    replayed =
                        append_entries(&entries, &mut pending, &mut cursor_id, &mut cursor_ts);
                }
            }
        }
    }
    Ok((pending, cursor_id, cursor_ts, replayed))
}

fn emit_ndjson_live_frame(
    writer: &mut EventTimedWriter,
    frame: &Frame,
    cursor_id: &mut u64,
    cursor_ts: &mut i64,
) -> bool {
    if frame.event == "resync" {
        if let Ok(data) = serde_json::from_str::<Value>(&frame.data) {
            let reason = data["reason"].as_str().unwrap_or("stream_reset");
            let latest_id = data["latest_event_id"].as_u64();
            let line = resync_line(reason, data["after_event_id"].as_u64(), latest_id, None);
            if !writer.emit_or_resync(&line, Some(*cursor_id)) {
                return false;
            }
            if let Some(latest_id) = latest_id {
                *cursor_id = latest_id;
            }
        }
        return true;
    }
    let Some(id) = frame.id.map(|id| u64::try_from(id).unwrap_or(0)) else {
        return true;
    };
    if id <= *cursor_id {
        return true;
    }
    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&frame.data) else {
        return true;
    };
    let recorded_at_ms = obj
        .get("recorded_at_ms")
        .and_then(Value::as_i64)
        .unwrap_or(*cursor_ts);
    if recorded_at_ms < *cursor_ts {
        let _ = writer.emit_line(&resync_line(
            "stream_reset",
            Some(*cursor_id),
            Some(id),
            Some(recorded_at_ms),
        ));
        return false;
    }
    obj.insert("type".to_string(), Value::String("event".to_string()));
    if !writer.emit_or_resync(&Value::Object(obj).to_string(), Some(*cursor_id)) {
        return false;
    }
    *cursor_id = id;
    *cursor_ts = recorded_at_ms;
    true
}

fn open_stream<T>(
    mut stream: UnixStream,
    state: &Arc<IpcState>,
    head: &str,
    deadline: StreamDeadline,
    catch_up: impl FnMut(&PostgresStore) -> Result<(T, i64), StoreError>,
) -> Option<(EventTimedWriter, Subscription, T)> {
    if deadline_expired(deadline) {
        let _ = write_json_error(&mut stream, 401, "unauthorized", "unauthorized", true);
        return None;
    }
    let live = state.pools.events_hub.subscribe();
    state.pools.ensure_stream_listener();
    let (data, floor) = match super::with_read(&state.pools.reader, catch_up) {
        Ok(caught) => caught,
        Err((status, msg)) => {
            let code = if status == 503 { "busy" } else { "internal" };
            let _ = write_json_error(&mut stream, status, code, &msg, true);
            return None;
        }
    };
    if deadline_expired(deadline) {
        let _ = write_json_error(&mut stream, 401, "unauthorized", "unauthorized", true);
        return None;
    }
    live.floor(floor);
    if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
        return None;
    }
    Some((EventTimedWriter::new(stream, WRITE_TIMEOUT), live, data))
}

pub(super) fn emit_ndjson_replay(
    writer: &mut EventTimedWriter,
    ready: &str,
    pending_lines: &[String],
    cursor_id: u64,
    deadline: StreamDeadline,
) -> bool {
    !deadline_expired(deadline)
        && writer.emit_line(ready).is_ok()
        && pending_lines
            .iter()
            .all(|line| !deadline_expired(deadline) && writer.emit_or_resync(line, Some(cursor_id)))
}

pub(super) fn emit_sse_replay(
    writer: &mut EventTimedWriter,
    frames: &[Arc<Frame>],
    deadline: StreamDeadline,
) -> bool {
    frames.iter().all(|frame| {
        !deadline_expired(deadline) && writer.emit_owned(frame.render().into_bytes()).is_ok()
    })
}

pub(super) fn serve_ndjson_events(
    mut stream: UnixStream,
    query: &str,
    state: &Arc<IpcState>,
    shutdown: &AtomicBool,
    deadline: StreamDeadline,
) {
    let Some(_slot) = acquire_stream_slot(&mut stream) else {
        return;
    };
    let start = match parse_events_query(query) {
        Ok(start) => start,
        Err(why) => {
            let _ = write_json_error(&mut stream, 400, "bad_request", &why, true);
            return;
        }
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson; charset=utf-8\r\n\
                Cache-Control: no-store\r\nConnection: close\r\n\r\n";
    let Some((
        mut writer,
        live,
        (latest_id, latest_ts, pending_lines, mut cursor_id, mut cursor_ts, replayed),
    )) = open_stream(stream, state, head, deadline, |conn| {
        let (latest_id, latest_ts) = latest_cursor(conn)?;
        let (pending, cid, cts, replayed) =
            collect_ndjson_catchup(conn, start, latest_id, latest_ts)?;
        let floor = i64::try_from(cid).unwrap_or(i64::MAX);
        Ok(((latest_id, latest_ts, pending, cid, cts, replayed), floor))
    })
    else {
        return;
    };
    let ready = json!({
        "type": "ready", "latest_id": latest_id,
        "recorded_at_ms": latest_ts, "replayed": replayed,
    })
    .to_string();
    if !emit_ndjson_replay(&mut writer, &ready, &pending_lines, cursor_id, deadline) {
        return;
    }
    let mut last_hb = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        let Some(wait) = bounded_wait(deadline, POLL_WAIT) else {
            return;
        };
        match live.recv_timeout(wait) {
            Ok(frame) => {
                let prev = cursor_id;
                if !emit_ndjson_live_frame(&mut writer, &frame, &mut cursor_id, &mut cursor_ts) {
                    return;
                }
                if cursor_id != prev {
                    last_hb = Instant::now();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if deadline_expired(deadline) {
                    return;
                }
                if last_hb.elapsed() >= HEARTBEAT_INTERVAL {
                    let hb = json!({
                        "type": "hb", "latest_id": cursor_id, "recorded_at_ms": cursor_ts,
                    })
                    .to_string();
                    if !writer.emit_or_resync(&hb, Some(cursor_id)) {
                        return;
                    }
                    last_hb = Instant::now();
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ =
                    writer.emit_line(&resync_line("slow_consumer", Some(cursor_id), None, None));
                return;
            }
        }
    }
}

fn stream_sse_live(
    writer: &mut EventTimedWriter,
    live: &Subscription,
    shutdown: &AtomicBool,
    deadline: StreamDeadline,
    mut sent: i64,
) {
    let mut last_hb = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        let Some(wait) = bounded_wait(deadline, PROBE) else {
            return;
        };
        match live.recv_timeout(wait) {
            Ok(frame) => {
                if frame.id.is_some_and(|id| id <= sent) {
                    continue;
                }
                sent = frame.id.unwrap_or(sent);
                if writer.emit_owned(frame.render().into_bytes()).is_err() {
                    return;
                }
                last_hb = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {
                if deadline_expired(deadline) {
                    return;
                }
                let bytes = if last_hb.elapsed() >= HEARTBEAT_INTERVAL {
                    last_hb = Instant::now();
                    b": keepalive\n\n".as_slice()
                } else {
                    PROBE_FRAME.as_bytes()
                };
                if writer.emit_raw(bytes).is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = writer.emit_owned(
                    crate::serve::stream::resync("slow_consumer", sent, None)
                        .render()
                        .into_bytes(),
                );
                return;
            }
        }
    }
    let _ = writer.emit_owned(crate::serve::stream::restart(sent).into_bytes());
}

pub(super) fn serve_api_sse(
    mut stream: UnixStream,
    query: &str,
    last_event_id: Option<&str>,
    state: &Arc<IpcState>,
    shutdown: &AtomicBool,
    deadline: StreamDeadline,
) {
    let Some(_slot) = acquire_stream_slot(&mut stream) else {
        return;
    };
    let wanted = match cursor(last_event_id, query) {
        Ok(wanted) => wanted,
        Err(why) => {
            let _ = write_json_error(&mut stream, 400, "bad_request", &why, true);
            return;
        }
    };
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
                Cache-Control: no-cache, no-store\r\nConnection: close\r\n\r\nretry: 3000\n\n";
    let Some((mut writer, live, (first, sent))) =
        open_stream(stream, state, head, deadline, |conn| {
            let (first, sent) = crate::serve::stream::catch_up_store(conn, wanted)?;
            Ok(((first, sent), sent))
        })
    else {
        return;
    };
    if !emit_sse_replay(&mut writer, &first, deadline) {
        return;
    }
    stream_sse_live(&mut writer, &live, shutdown, deadline, sent);
}
