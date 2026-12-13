//! The stream: its frames, its cursor, the hub's bounded fan-out, and,
//! through the test database as the reader login, the catch-up, the one
//! `LISTEN spawn_events` listener and a whole stream over HTTP.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::event::{EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::{ConnectOptions, PostgresStore};

use super::super::auth_token::{
    AuthPrincipal, DEVICE_STREAM_WINDOW, StreamDeadline, current_epoch_ms,
};
use super::super::transport::BoundServer;
use super::{
    Clocks, EmitOutcome, Ended, Frame, Hub, KEEPALIVE, POLL, PollWait, REPLAY_MAX, StreamWindow,
    TimedWriter, catch_up, cost, cursor, emit_raw_bounded, emit_sse_bounded, finish_chunked,
    listen, pump_live_frames, ready_payload, restart, resync, serve_stream, sse_word, stream_head,
    stream_window,
};
use crate::serve::stall::RecentStall;

/// The front door production serves through, on a port of its own.
fn front_door() -> BoundServer {
    BoundServer::bind("127.0.0.1:0").expect("listen")
}

/// `serve_stream` on the next request of `server`, with that request's
/// connection at the front door, as production hands it; the query is the
/// URL's, as `handle` routes it.
fn serve_next<S: super::StoreHandle>(
    server: &BoundServer,
    hub: &Hub,
    open: &dyn Fn() -> Result<S, String>,
    deadline: StreamDeadline,
    keepalive: Duration,
) -> Result<(), String> {
    let request = server.recv().map_err(|error| error.to_string())?;
    let abort = server.peers().client(&request).map(|client| client.abort);
    let query = request
        .url()
        .split_once('?')
        .map_or("", |(_, query)| query)
        .to_string();
    serve_stream(request, &query, deadline, hub, open, keepalive, abort)
}

#[test]
fn a_frame_is_id_event_and_one_data_line() {
    let frame = Frame {
        id: Some(42),
        event: "tool.started".to_string(),
        data: json!({"text": "two\nlines"}).to_string(),
    };
    assert_eq!(
        frame.render(),
        "id: 42\nevent: tool.started\ndata: {\"text\":\"two\\nlines\"}\n\n"
    );
    let note = Frame::note("resync", &json!({"reason": "behind"}));
    assert_eq!(
        note.render(),
        "event: resync\ndata: {\"reason\":\"behind\"}\n\n"
    );
    assert_eq!(sse_word("a\nb\rc"), "abc");
    assert_eq!(sse_word("\n"), "message");
}

/// Review S1: `?after=` as `/api/events` takes it, `?after_event_id=` its
/// alias, never both; `Last-Event-ID` (the browser's reconnect) first.
#[test]
fn the_cursor_is_last_event_id_else_after_or_its_alias() {
    assert_eq!(cursor(None, ""), Ok(None));
    assert_eq!(cursor(None, "after=3"), Ok(Some(3)));
    assert_eq!(cursor(None, "token=x&after=0"), Ok(Some(0)));
    assert_eq!(cursor(None, "after_event_id=7"), Ok(Some(7)));
    assert_eq!(cursor(Some("9"), "after_event_id=7"), Ok(Some(9)));
    assert_eq!(cursor(Some("9"), "after=3"), Ok(Some(9)));
    assert_eq!(cursor(Some(" "), "after_event_id=7"), Ok(Some(7)));
    assert_eq!(cursor(Some(" "), "after=4"), Ok(Some(4)));
    assert_eq!(cursor(None, "token=x&after_event_id=0"), Ok(Some(0)));
    for bad in [
        "after_event_id=-1",
        "after_event_id=x",
        "after_event_id=1.5",
        "after=",
        "after=x",
        "after=-2",
        "after=3&after_event_id=3",
        "after_event_id=1&after=2",
    ] {
        assert!(
            cursor(None, bad).is_err_and(|error| error.starts_with(super::BAD_REQUEST)),
            "{bad}"
        );
    }
    assert!(cursor(Some("abc"), "").is_err());
}

#[test]
fn the_hub_drops_a_slow_or_gone_stream_and_never_waits() {
    let hub = Hub::new(2);
    let fast = hub.subscribe();
    let slow = hub.subscribe();
    let gone = hub.subscribe();
    drop(gone);
    let frame = |id: i64| Arc::new(Frame::note("x", &json!(id)));
    let started = Instant::now();
    hub.publish(&frame(1));
    assert_eq!(hub.subscribers(), 2, "the gone one is dropped");
    assert_eq!(fast.recv().expect("one").data, "1");
    hub.publish(&frame(2));
    assert_eq!(fast.recv().expect("two").data, "2");
    // `slow` reads nothing: its channel of 2 is full at the third.
    hub.publish(&frame(3));
    assert_eq!(hub.subscribers(), 1, "the slow one is dropped");
    assert!(started.elapsed() < Duration::from_secs(1), "never waited");
    assert_eq!(fast.recv().expect("three").data, "3");
    let kept: Vec<String> = slow.try_iter().map(|frame| frame.data.clone()).collect();
    assert_eq!(kept, ["1", "2"]);
    assert!(slow.recv().is_err(), "then its channel is closed");
}

/// An opener of reader connections.
type Opener = Arc<dyn Fn() -> Result<PostgresStore, String> + Send + Sync>;

/// A test schema, its owner's store, and an opener of reader connections
/// in it (the dashboard's login).
fn reader_schema(case: &str) -> (spawn_postgres::testing::TestSchema, PostgresStore, Opener) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new(case);
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{}", &*schema);
    let reader = spawn_postgres::role_url_with_passfile(&owner, "spawn_reader", None)
        .expect("the reader's URL");
    let open = Arc::new(move || {
        PostgresStore::connect_with_options(
            &reader,
            &ConnectOptions {
                passfile: None,
                statement_timeout: Some(Duration::from_secs(10)),
            },
        )
        .map_err(|error| error.to_string())
    });
    (schema, store, open)
}

fn append(store: &PostgresStore, n: usize) -> i64 {
    let event = store
        .append(NewEvent {
            agent_id: AgentId::new("agent_worker_stream").expect("agent"),
            session_id: SessionId::new("session_worker_stream").expect("session"),
            execution_id: None,
            source: Source::Claude,
            source_event_id: Some(format!("stream-{n}")),
            kind: EventKind::MessageReceived {},
        })
        .expect("appended");
    i64::try_from(event.record.position.0).expect("an id")
}

fn ids(frames: &[Arc<Frame>]) -> Vec<i64> {
    frames.iter().filter_map(|frame| frame.id).collect()
}

#[test]
fn a_catch_up_replays_after_the_cursor_or_says_resync() {
    let (_schema, store, open) = reader_schema("stream_catch_up");
    let first = append(&store, 1);
    let second = append(&store, 2);
    let third = append(&store, 3);
    let reader = open().expect("the reader connects");
    let (frames, sent) = catch_up(&reader, None).expect("live only");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].event, "ready");
    assert_eq!(sent, third, "a live start sends nothing older");
    let (frames, sent) = catch_up(&reader, Some(first)).expect("a replay");
    assert_eq!(ids(&frames), [second, third]);
    assert_eq!(sent, third);
    let ready: Value = serde_json::from_str(&frames[0].data).expect("json");
    assert_eq!(ready, json!({"latest_event_id": third, "replayed": 2}));
    let replayed: Value = serde_json::from_str(&frames[1].data).expect("json");
    assert_eq!(replayed["id"], second);
    assert_eq!(replayed["session_id"], "session_worker_stream");
    assert_eq!(replayed["event_name"], "message.received");
    assert_eq!(frames[1].event, "message.received");
    // A cursor the log never reached: resync, nothing replayed.
    let (frames, _) = catch_up(&reader, Some(third + 1000)).expect("ahead");
    assert_eq!(frames[1].event, "resync");
    assert!(frames[1].data.contains("cursor_ahead"));
    assert!(ids(&frames).is_empty());
    // Further behind than REPLAY_MAX: resync.
    for n in 0..=REPLAY_MAX {
        append(&store, 10 + n);
    }
    let (frames, sent) = catch_up(&reader, Some(first)).expect("behind");
    assert_eq!(frames[1].event, "resync");
    let resync: Value = serde_json::from_str(&frames[1].data).expect("json");
    assert_eq!(resync["reason"], "behind");
    assert_eq!(resync["after_event_id"], first);
    assert!(ids(&frames).is_empty());
    assert_eq!(Some(sent), resync["latest_event_id"].as_i64());
}

#[test]
fn ready_carries_a_recent_stall_only_when_one_is_recorded() {
    // Healthy: the payload is exactly the old two fields.
    assert_eq!(
        ready_payload(7, 2, None),
        json!({"latest_event_id": 7, "replayed": 2})
    );
    // A recorded stall rides on `ready`, with the host readings it got.
    let stall = RecentStall {
        duration_ms: 4_200,
        detected_at_ms: 1_000,
        load_1m: Some(18.0),
        cpu_count: Some(8),
    };
    assert_eq!(
        ready_payload(7, 0, Some(stall.clone()))["recent_stall"],
        json!({"duration_ms": 4_200, "detected_at_ms": 1_000, "load_1m": 18.0, "cpu_count": 8})
    );
    // A host that says neither reports nulls, which the page leaves out.
    let bare = RecentStall {
        load_1m: None,
        cpu_count: None,
        ..stall
    };
    assert_eq!(
        ready_payload(7, 0, Some(bare))["recent_stall"]["load_1m"],
        Value::Null
    );
}

/// Wait at most `within` for a frame with id `id` on `receive`.
fn frame_with(receive: &super::Subscription, id: i64, within: Duration) -> Option<Arc<Frame>> {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if let Ok(frame) = receive.recv_timeout(Duration::from_millis(100))
            && frame.id == Some(id)
        {
            return Some(frame);
        }
    }
    None
}

#[test]
fn one_listener_fans_each_new_event_out_to_every_stream() {
    let (_schema, store, open) = reader_schema("stream_listener");
    append(&store, 1);
    let hub = Arc::new(Hub::new(64));
    let one = hub.subscribe();
    let two = hub.subscribe();
    // As each stream's catch-up does: the id it caught up to.
    let caught = catch_up(&open().expect("reader"), None)
        .expect("caught up")
        .1;
    one.floor(caught);
    two.floor(caught);
    let stop = Arc::new(AtomicBool::new(false));
    let listening = {
        let (hub, stop, open) = (Arc::clone(&hub), Arc::clone(&stop), Arc::clone(&open));
        std::thread::spawn(move || listen(&hub, &*open, &|| stop.load(Ordering::Acquire)))
    };
    let new = append(&store, 2);
    let got = frame_with(&one, new, Duration::from_secs(10)).expect("the first stream");
    assert_eq!(got.event, "message.received");
    assert!(
        frame_with(&two, new, Duration::from_secs(10)).is_some(),
        "the second"
    );
    stop.store(true, Ordering::Release);
    listening.join().expect("the listener ends");
}

/// Wait at most `within` for a frame of Spawn's own named `event` (no id).
fn note_with(receive: &super::Subscription, event: &str, within: Duration) -> Option<Arc<Frame>> {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if let Ok(frame) = receive.recv_timeout(Duration::from_millis(100))
            && frame.id.is_none()
            && frame.event == event
        {
            return Some(frame);
        }
    }
    None
}

/// PR #313 round 3: the Hardware board's tokens and dollars are the cost
/// record's, which the loop's fold writes after the `model.usage` frames.
/// A fold that changed the record reaches every stream as `event: cost`
/// (`{}`, no id) after it committed; another schema's fold (the database
/// is shared) does not.
#[test]
fn a_cost_fold_reaches_every_stream_as_a_cost_frame_and_another_schemas_does_not() {
    let (_schema, store, open) = reader_schema("stream_cost");
    let hub = Arc::new(Hub::new(64));
    let one = hub.subscribe();
    let two = hub.subscribe();
    let caught = catch_up(&open().expect("reader"), None)
        .expect("caught up")
        .1;
    one.floor(caught);
    two.floor(caught);
    let stop = Arc::new(AtomicBool::new(false));
    let listening = {
        let (hub, stop, open) = (Arc::clone(&hub), Arc::clone(&stop), Arc::clone(&open));
        std::thread::spawn(move || listen(&hub, &*open, &|| stop.load(Ordering::Acquire)))
    };
    // The listener listens once a live event reaches the streams.
    let live = append(&store, 1);
    assert!(frame_with(&one, live, Duration::from_secs(10)).is_some());
    assert!(frame_with(&two, live, Duration::from_secs(10)).is_some());
    let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("the test database");
    let mut other = postgres::Client::connect(&url, postgres::NoTls).expect("connects");
    other
        .execute("select pg_notify('spawn_cost', 'another_schema')", &[])
        .expect("another schema's fold");
    assert!(
        note_with(&one, "cost", Duration::from_secs(1)).is_none(),
        "another schema's fold is not this server's"
    );
    store
        .append(NewEvent {
            agent_id: AgentId::new("agent_worker_stream").expect("agent"),
            session_id: SessionId::new("session_worker_stream").expect("session"),
            execution_id: Some(ExecutionId::for_command(CommandId(1))),
            source: Source::Claude,
            source_event_id: Some("usage:msg_stream".to_string()),
            kind: EventKind::ModelUsage {
                message_id: "msg_stream".to_string(),
                model: "model-x".to_string(),
                at_ms: store.database_now_ms().expect("now"),
                input_tokens: 15,
                output_tokens: 0,
                cache_write_tokens: 0,
                cache_read_tokens: 0,
            },
        })
        .expect("a model call");
    assert_eq!(
        store
            .cost_record(
                &json!({"model-x": {"input": 3, "output": 15, "cache_write": 3.75,
                                            "cache_read": 0.3}})
            )
            .expect("the cost step's fold"),
        1
    );
    for stream in [&one, &two] {
        let frame = note_with(stream, "cost", Duration::from_secs(10)).expect("the cost frame");
        assert_eq!(*frame, cost());
        assert_eq!(frame.render(), "event: cost\ndata: {}\n\n");
    }
    stop.store(true, Ordering::Release);
    listening.join().expect("the listener ends");
}

/// A fold may commit while the listener cannot listen (its connection
/// failed while pages streamed, or it had not listened yet), and its
/// notification is not kept for it: once it listens, every stream gets
/// one cost frame.
#[test]
fn a_listener_that_could_not_listen_while_pages_streamed_sends_a_cost_frame_once_it_does() {
    let (_schema, _store, open) = reader_schema("stream_deaf");
    let hub = Arc::new(Hub::new(64));
    let one = hub.subscribe();
    let caught = catch_up(&open().expect("reader"), None)
        .expect("caught up")
        .1;
    one.floor(caught);
    let stop = Arc::new(AtomicBool::new(false));
    let listening = {
        let (hub, stop, open) = (Arc::clone(&hub), Arc::clone(&stop), Arc::clone(&open));
        std::thread::spawn(move || {
            let failed = AtomicBool::new(false);
            let flaky = || {
                if failed.swap(true, Ordering::AcqRel) {
                    open()
                } else {
                    Err("the database restarts".to_string())
                }
            };
            listen(&hub, &flaky, &|| stop.load(Ordering::Acquire));
        })
    };
    let frame = note_with(&one, "cost", Duration::from_secs(10)).expect("a cost frame");
    assert_eq!(*frame, cost());
    assert!(
        note_with(&one, "cost", Duration::from_millis(600)).is_none(),
        "one, and none while nothing is folded"
    );
    stop.store(true, Ordering::Release);
    listening.join().expect("the listener ends");
}

#[test]
fn a_whole_stream_over_http_replays_keeps_alive_and_goes_on_live() {
    let (_schema, store, open) = reader_schema("stream_http");
    let first = append(&store, 1);
    let second = append(&store, 2);
    let hub = Arc::new(Hub::new(64));
    let server = front_door();
    let port = server.address().port();
    let serving = {
        let (hub, open) = (Arc::clone(&hub), Arc::clone(&open));
        std::thread::spawn(move || {
            serve_next(
                &server,
                &hub,
                &*open,
                StreamDeadline::Unbounded,
                Duration::from_millis(200),
            )
        })
    };
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    client
        .write_all(
            format!(
                "GET /api/stream?after_event_id={first} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("send");
    let mut seen = String::new();
    let mut buffer = [0u8; 4096];
    let mut read_until = |seen: &mut String, wanted: &str| {
        while !seen.contains(wanted) {
            let n = client.read(&mut buffer).expect("read");
            assert!(n > 0, "closed before {wanted:?}: {seen}");
            seen.push_str(&String::from_utf8_lossy(&buffer[..n]));
        }
    };
    read_until(&mut seen, ": keepalive\n\n");
    assert!(seen.starts_with("HTTP/1.1 200 OK\r\n"), "{seen}");
    assert!(seen.contains("Content-Type: text/event-stream"), "{seen}");
    assert!(seen.contains("retry: 3000\n\n"));
    assert!(seen.contains("event: ready\n"));
    assert!(seen.contains(&format!("id: {second}\nevent: message.received\ndata: ")));
    assert!(
        !seen.contains(&format!("id: {first}\n")),
        "nothing at or before the cursor"
    );
    // A live frame, and the replayed one again (from the listener's side),
    // which is not sent twice.
    hub.publish(&Arc::new(Frame {
        id: Some(second),
        event: "message.received".to_string(),
        data: "{}".to_string(),
    }));
    hub.publish(&Arc::new(Frame {
        id: Some(second + 1),
        event: "tool.started".to_string(),
        data: "{\"live\":true}".to_string(),
    }));
    read_until(&mut seen, "data: {\"live\":true}\n\n");
    assert_eq!(
        seen.matches(&format!("id: {second}\n")).count(),
        1,
        "{seen}"
    );
    drop(client);
    // The page gone, the next keepalive's write fails and the stream ends.
    let until = Instant::now() + Duration::from_secs(10);
    while !serving.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(serving.is_finished(), "the stream ended with its page");
    serving.join().expect("joined").expect("no error");
    // Its channel closed with it: the next frame drops it from the hub.
    hub.publish(&Arc::new(Frame::note("x", &json!(0))));
    assert_eq!(hub.subscribers(), 0, "its channel is dropped with it");
}

#[test]
fn every_resync_has_one_shape() {
    for (frame, latest) in [
        (resync("behind", 3, Some(9)), json!(9)),
        (resync("slow_consumer", 3, None), Value::Null),
    ] {
        let data: Value = serde_json::from_str(&frame.data).expect("json");
        let mut keys: Vec<&str> = data
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["after_event_id", "latest_event_id", "reason"]);
        assert_eq!(data["latest_event_id"], latest);
        assert_eq!(frame.event, "resync");
    }
}

/// A writer whose bytes the test reads afterwards.
struct Kept(Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for Kept {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `live`'s frames as a stream from `sent` writes them, and how it ended.
fn pumped(live: &super::Subscription, sent: i64) -> (Ended, String) {
    let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut writer = TimedWriter::new(
        Box::new(Kept(Arc::clone(&kept))),
        Duration::from_secs(5),
        None,
    );
    let ended = pump_live_frames(
        live,
        &mut writer,
        sent,
        KEEPALIVE,
        false,
        StreamDeadline::Unbounded,
    );
    let text = String::from_utf8(
        kept.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    )
    .expect("utf-8");
    (ended, text)
}

/// SIGTERM's drain (`Hub::close_all`): each stream sends what its channel
/// holds, then `retry: 250` and `event: restart` with the id it reached
/// (no `id:` line, so the page's `Last-Event-ID` stays its last event's),
/// and ends in order; one that subscribes afterwards is ended so at once.
#[test]
fn a_restart_ends_each_stream_with_a_short_retry_after_its_frames() {
    let hub = Hub::new(8);
    let live = hub.subscribe();
    hub.publish(&Arc::new(Frame {
        id: Some(7),
        event: "tool.started".to_string(),
        data: "{}".to_string(),
    }));
    hub.close_all();
    assert_eq!(hub.subscribers(), 0);
    assert!(live.restarting());
    let (ended, text) = pumped(&live, 3);
    assert_eq!(ended, Ended::Restarted);
    assert_eq!(
        text,
        "id: 7\nevent: tool.started\ndata: {}\n\n\
         retry: 250\nevent: restart\ndata: {\"after_event_id\":7}\n\n"
    );
    let late = hub.subscribe();
    assert_eq!(hub.subscribers(), 0, "no stream joins a hub that restarts");
    assert_eq!(pumped(&late, 9), (Ended::Restarted, restart(9)));
    assert_eq!(
        restart(9),
        "retry: 250\nevent: restart\ndata: {\"after_event_id\":9}\n\n"
    );
    // A stream dropped for falling behind is still told `resync`.
    let other = Hub::new(1);
    let slow = other.subscribe();
    other.publish(&Arc::new(Frame::note("x", &json!(1))));
    other.publish(&Arc::new(Frame::note("x", &json!(2))));
    assert!(!slow.restarting());
    let (ended, text) = pumped(&slow, 0);
    assert_eq!(ended, Ended::Resynced);
    assert!(
        text.contains("event: resync") && !text.contains("restart"),
        "{text}"
    );
}

#[test]
fn a_gone_stream_is_pruned_at_once_not_at_the_next_frame() {
    let hub = Hub::new(4);
    let kept = hub.subscribe();
    let gone = hub.subscribe();
    assert_eq!(hub.subscribers(), 2);
    drop(gone);
    assert_eq!(hub.subscribers(), 1, "pruned without a publish");
    drop(kept);
    assert_eq!(hub.subscribers(), 0);
}

/// A writer that never takes a byte (a page that stopped reading).
struct Stuck;

impl Write for Stuck {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_hours(1));
        Ok(0)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_write_a_page_never_takes_ends_its_stream_in_time() {
    let mut writer = TimedWriter::new(Box::new(Stuck), Duration::from_millis(200), None);
    let started = Instant::now();
    let error = writer.emit(": keepalive\n\n").expect_err("timed out");
    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2));
    // The writer is spent: the next write fails at once too.
    assert!(writer.emit("x").is_err());
    let mut fine = TimedWriter::new(Box::new(Vec::new()), Duration::from_secs(1), None);
    assert!(fine.emit("event: ready\n\n").is_ok());
}

#[test]
fn a_listener_that_panics_is_started_again_by_the_next_stream() {
    let hub: &'static Hub = Box::leak(Box::new(Hub::new(4)));
    let _stream = hub.subscribe();
    hub.start(|| -> Result<PostgresStore, String> { panic!("the listener's connect panics") });
    let until = Instant::now() + Duration::from_secs(10);
    while hub.started() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!hub.started(), "started is cleared when its thread ends");
    hub.start(|| Err::<PostgresStore, _>("no database".to_string()));
    assert!(hub.started(), "the next stream starts it again");
}

/// Review H1: with nobody streaming, the listener holds no cursor; a page
/// that connects, reads `ready` and then sees an event appended must get
/// that event, every time (it was lost when the listener started from the
/// log's end, read after the event).
#[test]
fn after_an_idle_hub_a_new_stream_gets_its_first_live_event_every_round() {
    let (_schema, store, open) = reader_schema("stream_idle_rounds");
    append(&store, 0);
    let hub = Arc::new(Hub::new(64));
    let stop = Arc::new(AtomicBool::new(false));
    let listening = {
        let (hub, stop, open) = (Arc::clone(&hub), Arc::clone(&stop), Arc::clone(&open));
        std::thread::spawn(move || listen(&hub, &*open, &|| stop.load(Ordering::Acquire)))
    };
    for round in 1..=5 {
        // Idle: nobody streams, and the listener has seen that.
        let until = Instant::now() + Duration::from_secs(10);
        while hub.subscribers() > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(hub.subscribers(), 0, "round {round}: idle");
        std::thread::sleep(Duration::from_millis(1200));
        let server = front_door();
        let port = server.address().port();
        let serving = {
            let (hub, open) = (Arc::clone(&hub), Arc::clone(&open));
            std::thread::spawn(move || {
                serve_next(
                    &server,
                    &hub,
                    &*open,
                    StreamDeadline::Unbounded,
                    Duration::from_millis(200),
                )
            })
        };
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        client
            .write_all(
                format!("GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
            )
            .expect("send");
        let mut seen = String::new();
        let mut buffer = [0u8; 4096];
        let mut read_until = |seen: &mut String, wanted: &str| {
            let until = Instant::now() + Duration::from_secs(10);
            while !seen.contains(wanted) && Instant::now() < until {
                match client.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.push_str(&String::from_utf8_lossy(&buffer[..n])),
                }
            }
            seen.contains(wanted)
        };
        assert!(
            read_until(&mut seen, "event: ready\n"),
            "round {round}: {seen}"
        );
        let new = append(&store, round);
        assert!(
            read_until(&mut seen, &format!("id: {new}\n")),
            "round {round}: the first live event {new} was not sent: {seen}"
        );
        drop(client);
        serving.join().expect("joined").expect("no error");
    }
    stop.store(true, Ordering::Release);
    listening.join().expect("the listener ends");
}

/// Review N1: a stream that hands its floor and leaves (a connect and
/// drop) takes its floor with it: the next stream's start is its own, never
/// the gone one's, so no spurious `stream_reset` follows it.
#[test]
fn a_gone_streams_floor_leaves_with_it() {
    let hub = Hub::new(8);
    let gone = hub.subscribe();
    gone.floor(5);
    assert_eq!(hub.start_floor(), Some(5));
    drop(gone);
    assert_eq!(hub.start_floor(), None, "nobody streams");
    let next = hub.subscribe();
    assert_eq!(hub.start_floor(), None, "its catch-up not read yet");
    next.floor(1000);
    assert_eq!(hub.start_floor(), Some(1000), "not the gone stream's 5");
}

/// Review N2: two streams attaching to an idle hub at once: the listener
/// starts only when both have handed their floors, from the lower, so the
/// event between the two catch-ups reaches the one that caught up first.
#[test]
fn concurrent_attaches_start_from_the_lowest_floor_once_all_are_handed() {
    let hub = Hub::new(8);
    let early = hub.subscribe();
    let late = hub.subscribe();
    late.floor(10);
    assert_eq!(
        hub.start_floor(),
        None,
        "the early one is still catching up"
    );
    early.floor(8);
    assert_eq!(hub.start_floor(), Some(8));
    drop(early);
    assert_eq!(hub.start_floor(), Some(10));
}

/// Review S1: `GET /api/stream?after=<id>` over HTTP replays the events
/// after it, as `?after_event_id=` does.
#[test]
fn a_stream_with_after_replays_the_events_after_it() {
    let (_schema, store, open) = reader_schema("stream_after");
    let ids: Vec<i64> = (1..=5).map(|n| append(&store, n)).collect();
    let hub = Arc::new(Hub::new(64));
    let server = front_door();
    let port = server.address().port();
    let serving = {
        let (hub, open) = (Arc::clone(&hub), Arc::clone(&open));
        std::thread::spawn(move || {
            serve_next(
                &server,
                &hub,
                &*open,
                StreamDeadline::Unbounded,
                Duration::from_millis(200),
            )
        })
    };
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let third = ids[2];
    client
        .write_all(
            format!("GET /api/stream?after={third} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
                .as_bytes(),
        )
        .expect("send");
    let mut seen = String::new();
    let mut buffer = [0u8; 4096];
    while !seen.contains(": keepalive\n\n") {
        let n = client.read(&mut buffer).expect("read");
        assert!(n > 0, "closed early: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buffer[..n]));
    }
    assert!(seen.contains("\"replayed\":2"), "{seen}");
    for id in &ids[..3] {
        assert!(
            !seen.contains(&format!("id: {id}\n")),
            "{id} is at or before the cursor: {seen}"
        );
    }
    let (fourth, fifth) = (ids[3], ids[4]);
    let (at4, at5) = (
        seen.find(&format!("id: {fourth}\n")).expect("the fourth"),
        seen.find(&format!("id: {fifth}\n")).expect("the fifth"),
    );
    assert!(at4 < at5, "in order: {seen}");
    drop(client);
    serving.join().expect("joined").expect("no error");
}

/// A stream server on `hub` for the churn test: each request on a thread
/// of its own with the real `KEEPALIVE` (only the probe can find a page
/// gone), `active` counting the streams still served; it stops at `stop`.
fn churn_server(
    hub: &Arc<Hub>,
    open: &Opener,
    stop: &Arc<AtomicBool>,
) -> (
    u16,
    Arc<std::sync::atomic::AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    let server = front_door();
    let port = server.address().port();
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (hub, open, counted, stop) = (
        Arc::clone(hub),
        Arc::clone(open),
        Arc::clone(&active),
        Arc::clone(stop),
    );
    let accepting = std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(50)) else {
                continue;
            };
            let (hub, open, counted) = (Arc::clone(&hub), Arc::clone(&open), Arc::clone(&counted));
            let abort = server.peers().client(&request).map(|client| client.abort);
            counted.fetch_add(1, Ordering::AcqRel);
            std::thread::spawn(move || {
                let query = request
                    .url()
                    .split_once('?')
                    .map(|(_, query)| query.to_string())
                    .unwrap_or_default();
                let outcome = serve_stream(
                    request,
                    &query,
                    StreamDeadline::Unbounded,
                    &hub,
                    &*open,
                    super::KEEPALIVE,
                    abort,
                );
                counted.fetch_sub(1, Ordering::AcqRel);
                outcome.expect("no error");
            });
        }
    });
    (port, active, accepting)
}

/// A page asking `path` of the server on `port`.
fn page(port: u16, path: &str) -> std::net::TcpStream {
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    client
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
        .expect("send");
    client
}

/// Read `client` into `seen` until it holds `wanted`.
fn read_to(client: &mut std::net::TcpStream, seen: &mut String, wanted: &str) {
    let mut buffer = [0u8; 4096];
    while !seen.contains(wanted) {
        let n = client.read(&mut buffer).expect("read");
        assert!(n > 0, "closed before {wanted:?}: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buffer[..n]));
    }
}

/// Task #574 (N252 Suite 2B): pages that vanish with a reset
/// (`SO_LINGER=0`) while their streams are quiet free every stream, its
/// writer and its hub channel within 2 s (the probe), not after a whole
/// `KEEPALIVE`, round after round of 64; and the streams after them still
/// catch up, resync and go on live.
#[test]
fn reset_pages_free_their_streams_within_two_seconds_round_after_round() {
    let (schema, store, _) = reader_schema("stream_reset_churn");
    // The owner's connections in the schema: the catch-ups of 64 streams
    // at once, without 64 restricted (600 000-round) logins per round.
    let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("the test database");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{}", &*schema);
    let open: Opener = Arc::new(move || {
        PostgresStore::connect_with_options(
            &owner,
            &ConnectOptions {
                passfile: None,
                statement_timeout: Some(Duration::from_secs(10)),
            },
        )
        .map_err(|error| error.to_string())
    });
    let first = append(&store, 1);
    let second = append(&store, 2);
    let third = append(&store, 3);
    let hub = Arc::new(Hub::new(64));
    let stop = Arc::new(AtomicBool::new(false));
    let (port, active, accepting) = churn_server(&hub, &open, &stop);
    for round in 1..=3 {
        let clients: Vec<std::net::TcpStream> = (0..64)
            .map(|_| {
                let mut client = page(port, "/api/stream");
                read_to(&mut client, &mut String::new(), "event: ready\n");
                client
            })
            .collect();
        assert_eq!(active.load(Ordering::Acquire), 64, "round {round}");
        assert_eq!(hub.subscribers(), 64, "round {round}");
        // Quiet streams; then every page resets its connection at once.
        std::thread::sleep(Duration::from_millis(300));
        for client in clients {
            rustix::net::sockopt::set_socket_linger(&client, Some(Duration::ZERO))
                .expect("SO_LINGER=0");
            drop(client);
        }
        let reset = Instant::now();
        while (active.load(Ordering::Acquire) > 0 || hub.subscribers() > 0)
            && reset.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let freed = reset.elapsed();
        assert_eq!(active.load(Ordering::Acquire), 0, "round {round}");
        assert_eq!(hub.subscribers(), 0, "round {round}");
        assert!(
            freed < Duration::from_secs(2),
            "round {round}: 64 reset streams freed in {freed:?}"
        );
    }
    // After the churn: a catch-up replays, a cursor past the log resyncs,
    // and a live frame still reaches a stream.
    let mut caught = page(port, &format!("/api/stream?after={first}"));
    let mut seen = String::new();
    read_to(&mut caught, &mut seen, &format!("id: {third}\n"));
    assert!(seen.contains("\"replayed\":2"), "{seen}");
    assert!(seen.contains(&format!("id: {second}\n")), "{seen}");
    let mut ahead = page(port, &format!("/api/stream?after={}", third + 1000));
    read_to(
        &mut ahead,
        &mut String::new(),
        "\"reason\":\"cursor_ahead\"",
    );
    hub.publish(&Arc::new(Frame {
        id: Some(third + 1),
        event: "tool.started".to_string(),
        data: "{\"live\":true}".to_string(),
    }));
    read_to(&mut caught, &mut seen, "data: {\"live\":true}\n\n");
    // A quiet stream's probes are comments, nothing more.
    read_to(&mut caught, &mut seen, ":\n\n");
    drop((caught, ahead));
    stop.store(true, Ordering::Release);
    accepting.join().expect("the acceptor ends");
}

/// Rev 1: a quiet stream writes the probe `:` every `PROBE` and, in its
/// place, `: keepalive` once its keepalive has passed since the last one:
/// probes come between keepalives, and keepalives are never closer than
/// the keepalive.
#[test]
fn a_quiet_stream_probes_between_keepalives() {
    let (_schema, store, open) = reader_schema("stream_quiet_keepalive");
    append(&store, 1);
    let hub = Arc::new(Hub::new(64));
    let keepalive = super::PROBE * 3;
    // Keepalives are never closer than this (one probe's slack).
    let spacing = super::PROBE * 2;
    let keep = ": keepalive\n\n";
    let server = front_door();
    let port = server.address().port();
    let serving = {
        let (hub, open) = (Arc::clone(&hub), Arc::clone(&open));
        std::thread::spawn(move || {
            serve_next(&server, &hub, &*open, StreamDeadline::Unbounded, keepalive)
        })
    };
    let mut client = page(port, "/api/stream");
    let mut seen = String::new();
    read_to(&mut client, &mut seen, "event: ready\n");
    let ready = Instant::now();
    // Each segment: the text after the last marker, read to the next.
    let mut segment = seen
        .split_once("event: ready\n")
        .map_or_else(String::new, |(_, rest)| rest.to_string());
    let mut quiet = Vec::new();
    let mut at = Vec::new();
    for _ in 0..2 {
        read_to(&mut client, &mut segment, keep);
        at.push(ready.elapsed());
        let (before, rest) = segment.split_once(keep).expect("a keepalive");
        quiet.push(before.to_string());
        segment = rest.to_string();
    }
    for (n, before) in quiet.iter().enumerate() {
        assert!(
            before.contains(super::PROBE_FRAME),
            "probes before keepalive {n}: {before:?}"
        );
    }
    assert!(at[0] >= spacing, "{at:?}");
    assert!(
        at[1].saturating_sub(at[0]) >= spacing,
        "keepalives closer than the keepalive: {at:?}"
    );
    drop(client);
    serving.join().expect("joined").expect("no error");
}

#[test]
fn stream_window_enforces_exact_deadline_bounds() {
    let at = |wall_ms: Option<i64>| Clocks {
        monotonic: Instant::now(),
        wall_ms,
    };
    let viewer = |expires_at_ms: i64| StreamDeadline::WallClock { expires_at_ms };
    assert_eq!(
        stream_window(StreamDeadline::Unbounded, at(Some(1_000))),
        StreamWindow::Unbounded
    );
    assert_eq!(
        stream_window(StreamDeadline::Unbounded, at(None)),
        StreamWindow::Unbounded
    );
    assert_eq!(
        stream_window(viewer(2_000), at(Some(1_500))),
        StreamWindow::Remaining(Duration::from_millis(500))
    );
    assert_eq!(
        stream_window(viewer(2_000), at(Some(2_000))),
        StreamWindow::Expired
    );
    assert_eq!(
        stream_window(viewer(2_000), at(Some(2_500))),
        StreamWindow::Expired
    );
    assert_eq!(
        stream_window(viewer(2_000), at(None)),
        StreamWindow::Expired
    );
}

/// B3: a device's window is read on the monotonic clock alone. Whatever the
/// time of day says (set back a year, set forward a year, unreadable), the
/// stream has exactly what is left of its five minutes, and nothing once
/// they have passed.
#[test]
fn a_device_stream_window_ignores_the_time_of_day() {
    const YEAR_MS: i64 = 365 * 24 * 3_600 * 1_000;
    let opened = Instant::now();
    let opened_wall_ms = current_epoch_ms().expect("clock");
    let walls = [
        Some(opened_wall_ms),
        Some(opened_wall_ms - YEAR_MS),
        Some(opened_wall_ms + YEAR_MS),
        Some(i64::MIN),
        Some(i64::MAX),
        None,
    ];
    for device in [
        AuthPrincipal::DeviceOperator {
            device_id: "dev_0123456789abcdef".to_string(),
            label: "iPad".to_string(),
            via_cookie: true,
        },
        AuthPrincipal::DeviceViewer {
            device_id: "dev_fedcba9876543210".to_string(),
            label: "Display".to_string(),
            via_cookie: false,
        },
    ] {
        let deadline = device.stream_deadline(opened);
        for wall_ms in walls {
            let after = |elapsed: Duration| {
                stream_window(
                    deadline,
                    Clocks {
                        monotonic: opened + elapsed,
                        wall_ms,
                    },
                )
            };
            assert_eq!(
                after(Duration::ZERO),
                StreamWindow::Remaining(DEVICE_STREAM_WINDOW),
                "as it opens, the time of day {wall_ms:?}"
            );
            assert_eq!(
                after(DEVICE_STREAM_WINDOW.saturating_sub(Duration::from_secs(1))),
                StreamWindow::Remaining(Duration::from_secs(1)),
                "a second before the end, the time of day {wall_ms:?}"
            );
            assert_eq!(
                after(DEVICE_STREAM_WINDOW),
                StreamWindow::Expired,
                "at the end, the time of day {wall_ms:?}"
            );
            assert_eq!(
                after(DEVICE_STREAM_WINDOW + Duration::from_hours(1)),
                StreamWindow::Expired,
                "an hour past the end, the time of day {wall_ms:?}"
            );
        }
    }
}

/// An opener whose next connection is made already. A stream bounded by a
/// short window must be ready inside it, and the reader's login alone
/// (600 000 PBKDF2 rounds) takes longer than such a window when the tests
/// beside it hold every CPU: the stream was then refused 401 for a window
/// already over, and its test failed only when run with the others. With
/// the connection made before the window is set, the window is the
/// stream's and not the login's.
fn connected(open: &Opener) -> Opener {
    let ready = std::sync::Mutex::new(Some(open().expect("the reader connects")));
    let open = Arc::clone(open);
    Arc::new(move || {
        let made = ready.lock().expect("the made connection's lock").take();
        made.map_or_else(|| open(), Ok)
    })
}

fn run_bounded_stream_once(
    hub: &Arc<Hub>,
    open: &Opener,
    deadline: StreamDeadline,
    connection_close: bool,
) -> (
    std::net::TcpStream,
    std::thread::JoinHandle<Result<(), String>>,
) {
    let server = front_door();
    let port = server.address().port();
    let serving = {
        let (hub, open) = (Arc::clone(hub), Arc::clone(open));
        std::thread::spawn(move || serve_next(&server, &hub, &*open, deadline, super::KEEPALIVE))
    };
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    let conn = if connection_close {
        "Connection: close\r\n"
    } else {
        ""
    };
    client
        .write_all(
            format!("GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{conn}\r\n").as_bytes(),
        )
        .expect("send");
    (client, serving)
}

#[test]
fn readonly_viewer_stream_closes_cleanly_on_expiry_even_when_idle() {
    let run_viewer_stream_once =
        |hub: &Arc<Hub>, open: &Opener, expires_at_ms: i64, connection_close: bool| {
            run_bounded_stream_once(
                hub,
                open,
                StreamDeadline::WallClock { expires_at_ms },
                connection_close,
            )
        };
    let (_schema, store, open) = reader_schema("stream_viewer_expiry");
    let first = append(&store, 1);
    let hub = Arc::new(Hub::new(64));

    // Already-expired viewer principal refuses with 401 before streaming 200 OK.
    let expired_at = current_epoch_ms().expect("clock") - 1_000;
    let (mut rejected, expired_serving) = run_viewer_stream_once(&hub, &open, expired_at, true);
    let mut rejected_raw = String::new();
    rejected.read_to_string(&mut rejected_raw).expect("eof");
    assert!(rejected_raw.starts_with("HTTP/1.1 401 "), "{rejected_raw}");
    assert!(
        rejected_raw.contains("WWW-Authenticate: Bearer"),
        "{rejected_raw}"
    );
    expired_serving.join().expect("joined").expect("no error");
    assert_eq!(hub.subscribers(), 0);

    // Idle stream with `Connection: close`: closes cleanly with TCP EOF + chunked 0-terminator.
    let reader = connected(&open);
    let close_exp = current_epoch_ms().expect("clock") + 1_200;
    let (mut close_client, close_serving) = run_viewer_stream_once(&hub, &reader, close_exp, true);
    let mut close_seen = String::new();
    read_to(&mut close_client, &mut close_seen, "event: ready\n");
    let mut close_rest = String::new();
    close_client
        .read_to_string(&mut close_rest)
        .expect("clean TCP EOF");
    assert!(close_rest.ends_with("0\r\n\r\n"), "{close_rest:?}");
    close_serving.join().expect("joined").expect("no error");
    assert_eq!(hub.subscribers(), 0);

    // Idle stream on keep-alive (no `Connection: close`): emits HTTP/1.1 `0\r\n\r\n` on expiry.
    let reader = connected(&open);
    let keepalive_exp = current_epoch_ms().expect("clock") + 1_200;
    let (mut ka_client, ka_serving) = run_viewer_stream_once(&hub, &reader, keepalive_exp, false);
    let mut ka_seen = String::new();
    read_to(&mut ka_client, &mut ka_seen, "event: ready\n");
    assert!(
        ka_seen.contains("Transfer-Encoding: chunked"),
        "{ka_seen:?}"
    );
    let mut ka_rest = String::new();
    read_to(&mut ka_client, &mut ka_rest, "0\r\n\r\n");
    drop(ka_client);
    ka_serving.join().expect("joined").expect("no error");
    hub.publish(&Arc::new(Frame {
        id: Some(first + 1),
        event: "tool.started".to_string(),
        data: "{\"after_expiry\":true}".to_string(),
    }));
    assert!(!close_rest.contains("after_expiry"), "{close_rest}");
    assert!(!ka_rest.contains("after_expiry"), "{ka_rest}");
    assert_eq!(hub.subscribers(), 0);
}

/// B3, on a live stream: one bounded on the monotonic clock is refused when
/// its window is already over, and otherwise closes cleanly when the window
/// ends, an idle one too, and sends nothing afterwards.
#[test]
fn a_monotonic_stream_closes_at_its_deadline_even_when_idle() {
    let (_schema, store, open) = reader_schema("stream_monotonic_deadline");
    let first = append(&store, 1);
    let hub = Arc::new(Hub::new(64));

    let over = StreamDeadline::Monotonic {
        closes_at: Instant::now(),
    };
    let (mut rejected, rejected_serving) = run_bounded_stream_once(&hub, &open, over, true);
    let mut rejected_raw = String::new();
    rejected.read_to_string(&mut rejected_raw).expect("eof");
    assert!(rejected_raw.starts_with("HTTP/1.1 401 "), "{rejected_raw}");
    rejected_serving.join().expect("joined").expect("no error");
    assert_eq!(hub.subscribers(), 0);

    let reader = connected(&open);
    let window = Duration::from_millis(1_200);
    let opened = Instant::now();
    let closing = StreamDeadline::Monotonic {
        closes_at: opened + window,
    };
    let (mut client, serving) = run_bounded_stream_once(&hub, &reader, closing, true);
    let mut seen = String::new();
    read_to(&mut client, &mut seen, "event: ready\n");
    let mut rest = String::new();
    client.read_to_string(&mut rest).expect("clean TCP EOF");
    assert!(rest.ends_with("0\r\n\r\n"), "{rest:?}");
    assert!(
        opened.elapsed() >= window,
        "closed {:?} after it opened, before its window of {window:?} ended",
        opened.elapsed()
    );
    serving.join().expect("joined").expect("no error");
    hub.publish(&Arc::new(Frame {
        id: Some(first + 1),
        event: "tool.started".to_string(),
        data: "{\"after_deadline\":true}".to_string(),
    }));
    assert!(!rest.contains("after_deadline"), "{rest}");
    assert_eq!(hub.subscribers(), 0);
}

/// A page whose socket takes little: its receive buffer is set small
/// before it connects, so the kernel never opens a wide window for it.
fn narrow_page(port: u16, path: &str) -> std::net::TcpStream {
    use rustix::net::{AddressFamily, SocketType};
    let socket =
        rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None).expect("a socket");
    rustix::net::sockopt::set_socket_recv_buffer_size(&socket, 8 * 1024).expect("SO_RCVBUF");
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    rustix::net::connect(&socket, &address).expect("connect");
    let mut client = std::net::TcpStream::from(socket);
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    client
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
        .expect("send");
    client
}

/// Round 3, B3: the deadline is the connection's. A page stops reading
/// while frames far larger than every buffer between it and the stream
/// are pushed at it, so a write waits for it when the stream's window
/// ends. The stream and its writer end at the deadline, not when the page
/// reads again; and when it does read again, after the deadline, it is
/// handed no frame: the write that waited was never finished, and what
/// the kernel had not sent was dropped with the connection.
#[test]
fn a_write_that_waits_at_the_deadline_is_never_finished() {
    /// One frame's data: more than the page's whole receive buffer.
    const FRAME: usize = 1 << 20;
    /// Frames pushed: far more than fits on the way, fewer than the hub's
    /// channel holds (the page is cut off by its deadline, not as a slow
    /// consumer).
    const FRAMES: usize = 48;
    let (_schema, store, open) = reader_schema("stream_backpressure_deadline");
    let first = append(&store, 1);
    let hub = Arc::new(Hub::new(64));
    // Made before the window is set: the window is spent on neither.
    let padding = "x".repeat(FRAME);
    let frames: Vec<Arc<Frame>> = (0..FRAMES)
        .map(|n| {
            Arc::new(Frame {
                id: Some(first + 1 + i64::try_from(n).expect("a small number")),
                event: "tool.started".to_string(),
                data: format!("{{\"frame\":{n},\"padding\":\"{padding}\"}}"),
            })
        })
        .collect();
    let reader = connected(&open);
    let server = front_door();
    let port = server.address().port();
    let window = Duration::from_millis(2_500);
    let opened = Instant::now();
    let closes_at = opened + window;
    let serving = {
        let hub = Arc::clone(&hub);
        std::thread::spawn(move || {
            let outcome = serve_next(
                &server,
                &hub,
                &*reader,
                StreamDeadline::Monotonic { closes_at },
                super::KEEPALIVE,
            );
            (outcome, Instant::now())
        })
    };
    let mut client = narrow_page(port, "/api/stream");
    let mut seen = String::new();
    read_to(&mut client, &mut seen, "event: ready\n");
    // The page reads nothing from here on. Every frame is in the stream's
    // channel at once; it writes them one after another until one waits.
    for frame in &frames {
        hub.publish(frame);
    }
    assert!(
        Instant::now() < closes_at,
        "the frames were pushed only after the window: the test proves nothing"
    );
    assert_eq!(hub.subscribers(), 1, "none was dropped as a slow consumer");
    // (a) The stream and its writer end at the deadline, with the page
    // still not reading.
    let (outcome, ended) = serving.join().expect("joined");
    outcome.expect("no error");
    assert!(ended >= closes_at, "ended before its window did");
    let late = ended.saturating_duration_since(closes_at);
    // Well inside the 5 s a stream waits for a writer nothing let go of.
    assert!(
        late < Duration::from_secs(2),
        "the stream ended {late:?} after its deadline"
    );
    assert_eq!(hub.subscribers(), 0);
    // (b) Well after the deadline the page reads again, to the end.
    std::thread::sleep(Duration::from_millis(300));
    let mut rest = Vec::new();
    let clean = client.read_to_end(&mut rest).is_ok();
    let rest = String::from_utf8_lossy(&rest);
    assert!(!clean, "the connection was reset, not ended in order");
    assert!(
        rest.len() < FRAME,
        "{} bytes reached the page after the deadline: a whole frame's worth",
        rest.len()
    );
    assert!(
        !rest.contains("\"}\n\n"),
        "a frame was finished after the deadline"
    );
    assert!(!rest.ends_with("0\r\n\r\n"), "no end in order either");
}

/// Round 4: the deadline is held at the front door, for frames whose write
/// ended in time too. A page stops reading while frames are written to it,
/// until everything between the stream and the page is full; it then takes
/// just enough for the last write to end, so every write has ended well
/// (`Sent`) and none waits: the last frames sit at the front door, or on
/// the bridge behind it. At the deadline the front door resets the page
/// itself, before the stream has asked it anything; the stream, coming to
/// its deadline late, is given no end in order; and the page, reading
/// again after the deadline, finds the reset and never the last frame.
#[test]
fn a_frame_backed_up_at_the_front_door_is_never_passed_on_after_the_deadline() {
    /// One frame's data: small beside what waits on the way.
    const FRAME: usize = 16 * 1024;
    let server = front_door();
    let mut page = narrow_page(server.address().port(), "/api/stream");
    let request = server.recv().expect("the stream's request");
    let abort = server
        .peers()
        .client(&request)
        .expect("its connection")
        .abort;
    let closes_at = Instant::now() + Duration::from_secs(4);
    let deadline = StreamDeadline::Monotonic { closes_at };
    // As `serve_stream` opens a stream: the deadline, then the head.
    abort.bound(deadline);
    let mut writer = TimedWriter::new(
        request.into_writer(),
        super::WRITE_TIMEOUT,
        Some(abort.clone()),
    );
    assert_eq!(
        emit_raw_bounded(&mut writer, &stream_head(true), deadline),
        EmitOutcome::Sent
    );
    let mut seen = String::new();
    read_to(&mut page, &mut seen, "retry: 3000\n\n");
    // The page reads nothing from here on, and frames are written until
    // one's write waits for it.
    let stop = Arc::new(AtomicBool::new(false));
    let (tell, written) = std::sync::mpsc::channel();
    let writing = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let padding = "x".repeat(FRAME);
            let mut id = 0;
            loop {
                let frame = Frame {
                    id: Some(id),
                    event: "tool.started".to_string(),
                    data: format!("{{\"frame\":{id},\"padding\":\"{padding}\"}}"),
                };
                let outcome = emit_sse_bounded(&mut writer, &frame.render(), true, deadline);
                if outcome != EmitOutcome::Sent
                    || tell.send(id).is_err()
                    || stop.load(Ordering::Acquire)
                {
                    return (writer, outcome);
                }
                id += 1;
            }
        })
    };
    let mut last = None;
    while let Ok(id) = written.recv_timeout(Duration::from_millis(500)) {
        last = Some(id);
    }
    stop.store(true, Ordering::Release);
    // That write waits: the page takes a little at a time until it ends
    // (far less than what waits on the way: the kernel opens a sender's
    // window again only once a few of its largest segments are read).
    let mut little = vec![0u8; 64 * 1024];
    let mut taken = 0;
    loop {
        match written.recv_timeout(Duration::from_millis(20)) {
            Ok(id) => last = Some(id),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                page.read_exact(&mut little).expect("the page reads");
                taken += little.len();
            }
        }
    }
    let (mut writer, outcome) = writing.join().expect("the writer's thread");
    assert_eq!(outcome, EmitOutcome::Sent, "every frame's write ended well");
    let last = last.expect("a frame was written");
    assert!(
        taken > 0,
        "no write waited for the page: nothing is known to be on its way"
    );
    assert!(
        Instant::now() < closes_at,
        "the frames were written only after the deadline: the test proves nothing"
    );
    assert!(!abort.severed(), "relayed until its deadline");
    // (a) The front door resets the page at the deadline. The stream has
    // not come to its deadline yet: it has asked for nothing.
    while !abort.severed() {
        assert!(
            Instant::now() < closes_at + Duration::from_secs(1),
            "the front door went on holding frames for the page past its deadline"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(Instant::now() >= closes_at, "reset before its deadline");
    // (b) The stream comes to its deadline late, and ends as it does: no
    // frame, and no end in order for a page that was reset.
    assert_eq!(
        emit_sse_bounded(&mut writer, super::PROBE_FRAME, true, deadline),
        EmitOutcome::Expired
    );
    finish_chunked(writer, true, Ended::Expired);
    // (c) Well after the deadline the page reads again, to the end.
    std::thread::sleep(Duration::from_millis(300));
    let mut rest = Vec::new();
    let clean = page.read_to_end(&mut rest).is_ok();
    let rest = String::from_utf8_lossy(&rest);
    assert!(!clean, "the connection was reset, not ended in order");
    assert!(
        !rest.contains(&format!("\"frame\":{last},")),
        "frame {last} was written in time but reached the page after the deadline"
    );
    assert!(!rest.ends_with("0\r\n\r\n"), "no end in order either");
}

/// R2-3: a re-page cycle that starts on an empty page waits against ONE
/// absolute `POLL` deadline. With a simulated clock, cost-only batches arrive
/// every 20 ms and each pass consumes one partial batch; the cycle must end at
/// `POLL` (exactly, in the simulation) instead of restarting a fresh 250 ms
/// wait after every batch. This is the starvation the R2-3 fix removes.
#[test]
fn cost_only_batches_cannot_extend_the_poll_beyond_poll_deadline() {
    use spawn_postgres::Hear;

    let t0 = Instant::now();
    let mut poll = PollWait::new(true, t0);
    let mut now = t0;
    let mut batches = 0usize;
    loop {
        let timeout = poll.timeout(now);
        // A cost-only batch lands after a 20 ms slice, capped by the time
        // left on the deadline (a real `hear` returns as soon as a notice
        // arrives).
        let slice = Duration::from_millis(20).min(timeout);
        now += slice;
        let wake = Hear {
            drained: 1,
            event_wake: false,
            cost_changed: true,
        };
        if poll.repage_after(&wake, now) {
            break;
        }
        poll.note_drained(wake.drained);
        batches += 1;
        assert!(batches < 100, "the deadline loop must terminate");
    }
    let elapsed = now.saturating_duration_since(t0);
    assert_eq!(
        elapsed, POLL,
        "continuous cost-only batches must cap the cycle at the absolute POLL"
    );
    // Twelve 20 ms partial batches advance the clock to 240 ms; the final
    // 10 ms slice reaches the 250 ms deadline and ends the cycle.
    assert_eq!(batches, 12, "one partial batch per 20 ms slice until POLL");
}

/// R2-3 decision table: an event-log notice or an empty drain ends the cycle
/// immediately; a partial cost-only batch before the deadline does not; the
/// absolute deadline ends even cost-only cycles; a non-empty page's first
/// pass is a zero-timeout drain that always re-pages.
#[test]
fn poll_wait_breaks_immediately_on_event_wake_or_empty_drain() {
    use spawn_postgres::Hear;

    let t0 = Instant::now();
    let poll = PollWait::new(true, t0);
    assert!(poll.repage_after(
        &Hear {
            drained: 256,
            event_wake: true,
            cost_changed: false
        },
        t0 + Duration::from_millis(5)
    ));
    assert!(poll.repage_after(
        &Hear {
            drained: 0,
            event_wake: false,
            cost_changed: false
        },
        t0 + POLL
    ));
    assert!(!poll.repage_after(
        &Hear {
            drained: 1,
            event_wake: false,
            cost_changed: true
        },
        t0 + Duration::from_millis(10)
    ));
    assert!(poll.repage_after(
        &Hear {
            drained: 1,
            event_wake: false,
            cost_changed: true
        },
        t0 + POLL + Duration::from_millis(1)
    ));

    let drain = PollWait::new(false, t0);
    assert_eq!(drain.timeout(t0), Duration::ZERO);
    assert!(drain.repage_after(
        &Hear {
            drained: 3,
            event_wake: false,
            cost_changed: true
        },
        t0
    ));
}

/// R2-3 timeout transitions: a full `HEAR_BATCH_MAX` batch re-drains at
/// `ZERO`; a partial batch returns to the remaining deadline; a non-empty
/// page has no deadline and keeps using `ZERO` after a partial batch.
#[test]
fn poll_wait_full_batch_re_drains_at_zero_while_partial_returns_to_deadline() {
    let t0 = Instant::now();

    let mut poll = PollWait::new(true, t0);
    assert_eq!(poll.timeout(t0), POLL);
    poll.note_drained(spawn_postgres::HEAR_BATCH_MAX);
    assert_eq!(poll.timeout(t0 + Duration::from_millis(1)), Duration::ZERO);

    poll.note_drained(1);
    assert_eq!(
        poll.timeout(t0 + Duration::from_millis(100)),
        Duration::from_millis(150)
    );
    assert_eq!(poll.timeout(t0 + POLL), Duration::ZERO);

    let mut page = PollWait::new(false, t0);
    assert_eq!(page.timeout(t0), Duration::ZERO);
    page.note_drained(1);
    assert_eq!(page.timeout(t0 + Duration::from_millis(5)), Duration::ZERO);
}
