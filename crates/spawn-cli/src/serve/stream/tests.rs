//! Consolidated contract matrix for SSE framing, cursors, Hub fan-out, and PG LISTEN catch-up.

#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use spawn_core::event::{EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, SessionId};
use spawn_core::port::EventLog;
use spawn_postgres::{ConnectOptions, PostgresStore};

use super::super::auth_token::{StreamDeadline, current_epoch_ms};
use super::super::transport::BoundServer;
use super::{
    Clocks, Frame, Hub, StreamWindow, catch_up, cursor, ready_payload, restart, resync,
    serve_stream, sse_word, stream_window,
};
use crate::serve::stall::RecentStall;

#[test]
fn sse_frame_cursor_window_and_hub_fanout_contract() {
    let frame = Frame {
        id: Some(42),
        event: "tool.started".into(),
        data: json!({"text": "two\nlines"}).to_string(),
    };
    assert_eq!(
        frame.render(),
        "id: 42\nevent: tool.started\ndata: {\"text\":\"two\\nlines\"}\n\n"
    );
    assert_eq!(
        Frame::note("resync", &json!({"reason": "behind"})).render(),
        "event: resync\ndata: {\"reason\":\"behind\"}\n\n"
    );
    assert_eq!(sse_word("a\nb\rc"), "abc");
    assert_eq!(sse_word("\n"), "message");

    assert_eq!(cursor(None, ""), Ok(None));
    assert_eq!(cursor(None, "after=3"), Ok(Some(3)));
    assert_eq!(cursor(None, "after_event_id=7"), Ok(Some(7)));
    assert_eq!(cursor(Some("9"), "after=3"), Ok(Some(9)));
    for bad in [
        "after=-1",
        "after=x",
        "after=3&after_event_id=3",
        "after_event_id=1.5",
    ] {
        assert!(cursor(None, bad).is_err(), "{bad}");
    }
    assert!(cursor(Some("abc"), "").is_err());

    let hub = Hub::new(2);
    let fast = hub.subscribe();
    let slow = hub.subscribe();
    let gone = hub.subscribe();
    drop(gone);
    let mk = |n: i64| Arc::new(Frame::note("x", &json!(n)));
    hub.publish(&mk(1));
    assert_eq!(hub.subscribers(), 2);
    assert_eq!(fast.recv().unwrap().data, "1");
    hub.publish(&mk(2));
    assert_eq!(fast.recv().unwrap().data, "2");
    hub.publish(&mk(3));
    assert_eq!(hub.subscribers(), 1);
    let kept: Vec<_> = slow.try_iter().map(|f| f.data.clone()).collect();
    assert_eq!(kept, ["1", "2"]);
    assert!(slow.recv().is_err());

    let resync_frame = resync("behind", 10, Some(20));
    assert_eq!(resync_frame.event, "resync");
    let restart_str = restart(10);
    assert!(restart_str.contains("retry:"));
    let ready = ready_payload(
        5,
        1,
        Some(RecentStall {
            duration_ms: 50,
            detected_at_ms: 100,
            load_1m: None,
            cpu_count: None,
        }),
    );
    assert!(ready["recent_stall"].is_object());

    let now = Instant::now();
    let now_ms = current_epoch_ms().unwrap_or(1_700_000_000_000);
    let win = stream_window(
        StreamDeadline::Unbounded,
        Clocks {
            monotonic: now,
            wall_ms: Some(now_ms),
        },
    );
    assert!(matches!(win, StreamWindow::Unbounded));
}

static STREAM_TEST_HUB: std::sync::LazyLock<Hub> = std::sync::LazyLock::new(|| Hub::new(16));

#[test]
fn sse_catch_up_listener_and_http_stream_over_pg() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database");
    let schema = spawn_postgres::testing::TestSchema::new("stream_matrix");
    let store = PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .unwrap();
    let sep = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{sep}options=-csearch_path%3D{}", &*schema);
    let reader_url = spawn_postgres::role_url_with_passfile(&owner, "spawn_reader", None).unwrap();
    let open = Arc::new(move || {
        PostgresStore::connect_with_options(
            &reader_url,
            &ConnectOptions {
                passfile: None,
                statement_timeout: Some(Duration::from_secs(10)),
            },
        )
        .map_err(|e| e.to_string())
    });

    let ev1 = store
        .append(NewEvent {
            agent_id: AgentId::new("agent_s1").unwrap(),
            session_id: SessionId::new("session_s1").unwrap(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("ev-1".into()),
            kind: EventKind::MessageReceived {},
        })
        .unwrap()
        .record
        .position
        .0;

    let reader = open().unwrap();
    let (replay, _) = catch_up(&reader, Some(0)).unwrap();
    assert!(
        replay
            .iter()
            .any(|f| f.id == Some(i64::try_from(ev1).unwrap()))
    );

    let open_clone = Arc::clone(&open);
    STREAM_TEST_HUB.start(move || open_clone());
    assert!(STREAM_TEST_HUB.started());

    let door = BoundServer::bind("127.0.0.1:0").unwrap();
    let addr = door.address();
    let open_http = Arc::clone(&open);
    let srv_h = std::thread::spawn(move || {
        let req = door.recv().unwrap();
        let abort = door.peers().client(&req).map(|c| c.abort);
        let q = req.url().split_once('?').map_or("", |(_, q)| q).to_string();
        let _ = serve_stream(
            req,
            &q,
            StreamDeadline::Monotonic {
                closes_at: Instant::now() + Duration::from_millis(400),
            },
            &STREAM_TEST_HUB,
            &|| open_http(),
            Duration::from_secs(10),
            abort,
        );
    });
    let mut cli = std::net::TcpStream::connect(addr).unwrap();
    cli.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write!(
        cli,
        "GET /api/stream?after=0 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .unwrap();
    let mut text = String::new();
    let _ = cli.read_to_string(&mut text);
    assert!(
        text.contains("event: ready") && text.contains(&format!("id: {ev1}")),
        "{text}"
    );
    let _ = srv_h.join();
}
