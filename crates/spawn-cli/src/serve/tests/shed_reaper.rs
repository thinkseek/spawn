// --- PR #460 R10 F5: ShedReaper bounded-pool / F4 handoff teeth -------

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use super::transport::TransportAbort;
use super::{
    BusyRefusals, ConnectionInFlight, GuardedRequest, MAX_SHED_QUEUE, Request, SHED_REAPERS,
    ShedItem, ShedReaper, request_has_lazy_body,
};

/// Poll a caller-owned [`ConnectionInFlight`] count until it reaches `want`
/// or `timeout` elapses.
fn r10_wait_count(
    tracker: &Arc<ConnectionInFlight>,
    conn_id: u64,
    want: usize,
    timeout: Duration,
) -> bool {
    wait_until(timeout, Duration::from_millis(2), || {
        tracker.count(conn_id) == want
    })
}

/// Snapshot the queued request URLs of a [`ShedReaper`].
fn r10_shed_queue_urls(reaper: &ShedReaper) -> Vec<String> {
    reaper
        .shared
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .waiting
        .iter()
        .map(|item| {
            item.guarded
                .as_ref()
                .expect("queued ShedItem owns its GuardedRequest")
                .request()
                .url()
                .to_owned()
        })
        .collect()
}

/// Open one headers-only lazy `Content-Length: 4096` POST against a
/// [`BoundServer`], returning `(front_client, request, live_abort)`.
fn r10_lazy_request(
    server: &BoundServer,
    port: u16,
    path: &str,
) -> (std::net::TcpStream, Request, TransportAbort) {
    use std::io::Write as _;
    let mut client = std::net::TcpStream::connect(("127.0.0.1", port))
        .unwrap_or_else(|e| panic!("connect r10 lazy client for {path}: {e}"));
    client.set_nodelay(true).expect("TCP_NODELAY");
    client
        .write_all(
            format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 4096\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap_or_else(|e| panic!("write r10 lazy headers for {path}: {e}"));
    let request = server
        .recv()
        .unwrap_or_else(|e| panic!("recv r10 lazy request for {path}: {e}"));
    assert!(
        request_has_lazy_body(&request),
        "{path}: Content-Length: 4096 must classify as a lazy body"
    );
    let abort = server
        .peers()
        .client(&request)
        .unwrap_or_else(|| panic!("{path}: missing relay peer"))
        .abort
        .clone();
    (client, request, abort)
}

/// Timing safety watchdog: waits `after` for `finish()` to signal completion;
/// on timeout it sets `fired` and severs `watch_abort` so an inline-blocking
/// regression fails its tight timing assertion instead of hanging the suite.
struct SeverWatchdog {
    fired: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: std::thread::JoinHandle<()>,
}

impl SeverWatchdog {
    fn spawn(watch_abort: TransportAbort, after: Duration) -> Self {
        let fired = Arc::new(AtomicBool::new(false));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let fired_t = Arc::clone(&fired);
        let done_t = Arc::clone(&done);
        let handle = std::thread::spawn(move || {
            let (lock, cvar) = &*done_t;
            let mut is_done = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let deadline = Instant::now() + after;
            while !*is_done {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (guard, timeout) = cvar
                    .wait_timeout(is_done, rem)
                    .unwrap_or_else(PoisonError::into_inner);
                is_done = guard;
                if timeout.timed_out() {
                    break;
                }
            }
            if !*is_done {
                fired_t.store(true, AtomicOrdering::Release);
                let _ = watch_abort.abort_within(Duration::from_secs(2));
            }
        });
        Self {
            fired,
            done,
            handle,
        }
    }

    fn finish(self) -> bool {
        let (lock, cvar) = &*self.done;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cvar.notify_all();
        self.handle.join().expect("watchdog thread must not panic");
        self.fired.load(AtomicOrdering::Acquire)
    }
}

/// Park [`MAX_SHED_QUEUE`] real lazy request bundles with bridge-less
/// unresponsive aborts into `reaper`, returning their front clients and real
/// relay aborts.
fn fill_unconfirmed_shed_queue(
    server: &BoundServer,
    port: u16,
    tracker: &Arc<ConnectionInFlight>,
    reaper: &mut ShedReaper,
    id_base: u64,
    prefix: &str,
) -> (Vec<std::net::TcpStream>, Vec<TransportAbort>) {
    let mut clients = Vec::with_capacity(MAX_SHED_QUEUE);
    let mut real_aborts = Vec::with_capacity(MAX_SHED_QUEUE);
    for i in 0..MAX_SHED_QUEUE {
        let (client, request, abort) = r10_lazy_request(server, port, &format!("{prefix}-{i}"));
        clients.push(client);
        real_aborts.push(abort);
        let id = id_base + i as u64;
        let item = ShedItem {
            guarded: Some(GuardedRequest::test_wrap_tracked(request, tracker, id)),
            abort: TransportAbort::test_unresponsive(id),
        };
        assert!(
            reaper.try_push_back(item).is_ok(),
            "{prefix}: filler {i} fits strict cap"
        );
    }
    assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);
    (clients, real_aborts)
}

/// Scale `reaper` to [`SHED_REAPERS`], sever all `aborts`, wait for every id in
/// `drain_ids` to reach count 0, and verify `close_by` joins cleanly.
fn scale_sever_and_drain_reaper(
    reaper: &mut ShedReaper,
    tracker: &Arc<ConnectionInFlight>,
    aborts: &[TransportAbort],
    drain_ids: std::ops::Range<u64>,
    scale_before_sever: bool,
    label: &str,
) {
    reaper.fail_spawn = false;
    if scale_before_sever {
        assert!(
            wait_until(Duration::from_secs(5), Duration::from_millis(2), || {
                reaper.ensure_reaper_capacity();
                reaper.threads.len() >= SHED_REAPERS
            }),
            "{label}: pool scales to {SHED_REAPERS} reapers"
        );
    }
    for (i, abort) in aborts.iter().enumerate() {
        assert!(
            abort.abort_within(Duration::from_secs(5)),
            "{label}: abort {i} severs"
        );
    }
    if !scale_before_sever {
        for _ in 0..SHED_REAPERS {
            reaper.ensure_reaper_capacity();
        }
    }
    assert!(
        wait_until(Duration::from_secs(20), Duration::from_millis(5), || {
            drain_ids.clone().all(|id| tracker.count(id) == 0)
        }),
        "{label}: all bundles drained after bridge EOF"
    );
    assert!(
        reaper.close_by(Instant::now() + Duration::from_secs(10)),
        "{label}: fully-drained pool joins all reapers"
    );
}

/// Read an HTTP/1.1 response head (`\r\n\r\n`) from `stream` with a 10 s bound.
fn read_upgrade_head(stream: &mut std::net::TcpStream, label: &str) -> String {
    use std::io::Read as _;
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "{label}: head read timed out");
        let n = stream.read(&mut byte).expect("read head byte");
        assert_eq!(n, 1, "{label}: EOF while reading head");
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            return String::from_utf8_lossy(&head).into_owned();
        }
        assert!(head.len() < 4096, "{label}: head too large");
    }
}

/// R10 F1 (P1) + F2: with `fail_spawn = true` and an UNSEVERED lazy bundle,
/// `BusyRefusals::shed` returns in `< 150 ms`, parks the item without inline
/// drop, and drains it once spawn is re-enabled and the live bridge severs.
#[test]
fn r10_shed_fail_spawn_parks_unsevered_and_drains_after_sever() {
    const ID: u64 = 9_003_001;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t1 server");
    let port = server.address().port();
    let mut busy = BusyRefusals::default();
    busy.shed_reaper.fail_spawn = true;

    let (lazy_client, lazy_request, live_abort) =
        r10_lazy_request(&server, port, "/api/r10-t1-park");
    let fake_abort = TransportAbort::test_unresponsive(ID);
    let guarded = GuardedRequest::test_wrap_tracked(lazy_request, &busy.in_flight, ID);
    assert_eq!(busy.in_flight.count(ID), 1);

    let watchdog = SeverWatchdog::spawn(live_abort.clone(), Duration::from_millis(500));
    let shed_start = Instant::now();
    busy.shed(guarded, &fake_abort, "r10-t1-fail-spawn");
    let shed_elapsed = shed_start.elapsed();
    watchdog.finish();

    assert!(shed_elapsed < Duration::from_millis(150), "took {shed_elapsed:?}");
    assert_eq!(busy.shed_reaper.queue_len(), 1);
    assert!(busy.shed_reaper.threads.is_empty());
    assert_eq!(busy.in_flight.count(ID), 1);

    busy.shed_reaper.fail_spawn = false;
    busy.shed_reaper.ensure_reaper_capacity();
    assert_eq!(busy.shed_reaper.threads.len(), 1);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(busy.in_flight.count(ID), 1);

    assert!(live_abort.abort_within(Duration::from_secs(5)));
    assert!(r10_wait_count(&busy.in_flight, ID, 0, Duration::from_secs(10)));
    drop((lazy_client, busy, server));
}

/// R10 F2: one blocked reaper drain must not stall a second already-severed
/// item; `close_by` returns `false` within `< 300 ms` and detaches stuck
/// threads, which still drain after the bridge severs.
#[test]
fn r10_shed_reaper_multi_reaper_isolation_and_bounded_close() {
    const ID_A: u64 = 9_004_001;
    const ID_B: u64 = 9_004_002;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t2 server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());
    let mut reaper = ShedReaper::new();

    let (client_a, request_a, abort_a_live) = r10_lazy_request(&server, port, "/api/r10-t2-a");
    let item_a = ShedItem {
        guarded: Some(GuardedRequest::test_wrap_tracked(request_a, &tracker, ID_A)),
        abort: abort_a_live.clone(),
    };
    assert!(reaper.try_push_back(item_a).is_ok());
    reaper.ensure_reaper_capacity();
    assert_eq!(reaper.threads.len(), 1);
    assert!(wait_until(Duration::from_secs(5), Duration::from_millis(2), || {
        reaper
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            == 1
    }));
    assert_eq!(tracker.count(ID_A), 1);

    let (client_b, request_b, abort_b) = r10_lazy_request(&server, port, "/api/r10-t2-b");
    assert!(abort_b.abort_within(Duration::from_secs(5)));
    let item_b = ShedItem {
        guarded: Some(GuardedRequest::test_wrap_tracked(request_b, &tracker, ID_B)),
        abort: abort_b,
    };
    assert!(reaper.try_push_back(item_b).is_ok());
    reaper.ensure_reaper_capacity();
    assert_eq!(reaper.threads.len(), 2);
    assert!(r10_wait_count(&tracker, ID_B, 0, Duration::from_secs(10)));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(tracker.count(ID_A), 1);
    assert_eq!(reaper.threads.len(), 2);

    let watchdog = SeverWatchdog::spawn(abort_a_live.clone(), Duration::from_millis(600));
    let close_start = Instant::now();
    let drained = reaper.close_by(Instant::now() + Duration::from_millis(100));
    let close_elapsed = close_start.elapsed();
    assert!(!watchdog.finish(), "R12 F4 watchdog must not fire");
    assert!(!drained);
    assert!(close_elapsed < Duration::from_millis(300), "took {close_elapsed:?}");
    assert!(reaper.closed);
    assert!(reaper.threads.is_empty());

    assert!(abort_a_live.abort_within(Duration::from_secs(5)));
    assert!(r10_wait_count(&tracker, ID_A, 0, Duration::from_secs(10)));
    drop((client_b, client_a, reaper, server));
}

/// R10 F2 / R12 F1-F2 / R13 F2 queue state machine: `purge_eof` removes only
/// confirmed-EOF items, `try_push_back` rejects item 65 at strict cap 64, and
/// scaling to [`SHED_REAPERS`] admits item 65 and drains all 66 cleanly.
#[test]
fn r10_shed_queue_purges_severed_before_eviction_and_caps_at_64() {
    const ID_BASE: u64 = 9_005_000;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t3 server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());
    let mut reaper = ShedReaper::new();
    reaper.fail_spawn = true;

    let (mut clients, mut aborts, mut urls, mut items) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for i in 0..66u64 {
        let (client, request, abort) =
            r10_lazy_request(&server, port, &format!("/api/r10-t3-cap-{i}"));
        urls.push(request.url().to_owned());
        clients.push(client);
        aborts.push(abort.clone());
        let item_abort = if i == 0 {
            abort.test_unresponsive_with_bridge(ID_BASE)
        } else {
            TransportAbort::test_unresponsive(ID_BASE + i)
        };
        items.push(ShedItem {
            guarded: Some(GuardedRequest::test_wrap_tracked(request, &tracker, ID_BASE + i)),
            abort: item_abort,
        });
    }

    for item in items.drain(0..64) {
        assert!(reaper.try_push_back(item).is_ok());
    }
    assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);
    assert!(reaper.threads.is_empty());

    let purged = reaper.purge_eof();
    assert_eq!(purged.len(), 1);
    assert_eq!(purged[0].guarded.as_ref().unwrap().request().url(), urls[0]);
    assert!(purged[0].abort.bridge_eof());
    for item in purged {
        item.reap();
    }
    assert_eq!(tracker.count(ID_BASE), 0);
    assert_eq!(r10_shed_queue_urls(&reaper), urls[1..64].to_vec());
    assert_eq!(reaper.queue_len(), 63);

    assert!(reaper.try_push_back(items.remove(0)).is_ok());
    assert_eq!(r10_shed_queue_urls(&reaper), urls[1..65].to_vec());

    let rejected65 = reaper.try_push_back(items.remove(0)).expect_err("65th rejected");
    assert_eq!(rejected65.guarded.as_ref().unwrap().request().url(), urls[65]);
    assert_eq!(reaper.queue_len(), MAX_SHED_QUEUE);
    assert!(reaper.purge_eof().is_empty());

    reaper.fail_spawn = false;
    assert!(wait_until(Duration::from_secs(5), Duration::from_millis(2), || {
        reaper.ensure_reaper_capacity();
        reaper.threads.len() >= SHED_REAPERS
    }));
    assert_eq!(reaper.threads.len(), SHED_REAPERS);
    assert!(wait_until(Duration::from_secs(5), Duration::from_millis(2), || {
        reaper.queue_len() < MAX_SHED_QUEUE
    }));
    assert!(reaper.try_push_back(rejected65).is_ok());
    assert!(reaper.queue_len() <= MAX_SHED_QUEUE);
    assert!((1..66u64).all(|i| tracker.count(ID_BASE + i) == 1));

    scale_sever_and_drain_reaper(
        &mut reaper,
        &tracker,
        &aborts[1..66],
        ID_BASE..(ID_BASE + 66),
        false,
        "r10-t3",
    );
    drop((clients, reaper, server));
}

/// R10 F4: `GuardedRequest::upgrade` moves the in-flight guard into
/// `GuardedUpgrade` and holds count 1 across thread handoff until drop (normal
/// and panic unwind).
#[test]
fn r10_guarded_upgrade_handoff_keeps_count_until_drop_normal_and_panic() {
    use std::io::{Read as _, Write as _};
    const ID_NORMAL: u64 = 9_006_001;
    const ID_PANIC: u64 = 9_006_002;
    let tracker = Arc::new(ConnectionInFlight::new());
    let bind_and_upgrade = |path: &str, id: u64| {
        let http = tiny_http::Server::http("127.0.0.1:0").expect("bind tiny_http");
        let addr = http.server_addr().to_ip().expect("ip");
        let mut raw = std::net::TcpStream::connect(addr).expect("connect raw peer");
        raw.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        raw.write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("write upgrade");
        let request = http.recv().expect("recv upgrade");
        let guarded = GuardedRequest::test_wrap_tracked(request, &tracker, id);
        let resp = tiny_http::Response::empty(101).with_header(
            tiny_http::Header::from_bytes("Sec-WebSocket-Accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                .expect("accept header"),
        );
        (http, raw, guarded, resp)
    };

    let (http, mut raw, guarded, resp) = bind_and_upgrade("/r10-t4-upgrade", ID_NORMAL);
    assert_eq!(tracker.count(ID_NORMAL), 1);
    let upgraded = guarded.upgrade("websocket", resp);
    assert_eq!(tracker.count(ID_NORMAL), 1);
    let head_text = read_upgrade_head(&mut raw, "r10-t4");
    assert!(head_text.starts_with("HTTP/1.1 101"), "{head_text}");
    assert!(head_text.to_ascii_lowercase().contains("sec-websocket-accept: s3pplmbi"));

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let tracker_thread = Arc::clone(&tracker);
    let handoff = std::thread::spawn(move || {
        let mut upgraded = upgraded;
        assert_eq!(tracker_thread.count(ID_NORMAL), 1);
        let mut buf = [0_u8; 16];
        let n = upgraded.stream_mut().read(&mut buf).expect("read echo");
        assert_eq!(n, 1);
        upgraded.stream_mut().write_all(&buf[..n]).expect("write echo");
        upgraded.stream_mut().flush().expect("flush echo");
        ready_tx.send(()).expect("ready");
        release_rx.recv().expect("release");
    });

    raw.write_all(&[0xAB]).expect("send echo byte");
    let mut echo = [0_u8; 1];
    raw.read_exact(&mut echo).expect("read echo");
    assert_eq!(echo[0], 0xAB);
    ready_rx.recv_timeout(Duration::from_secs(5)).expect("barrier");
    assert_eq!(tracker.count(ID_NORMAL), 1);
    release_tx.send(()).expect("release");
    handoff.join().expect("handoff joined");
    assert!(r10_wait_count(&tracker, ID_NORMAL, 0, Duration::from_secs(5)));
    drop((raw, http));

    let (http2, raw2, guarded2, resp2) = bind_and_upgrade("/r10-t4-panic", ID_PANIC);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _upgraded = guarded2.upgrade("websocket", resp2);
        assert_eq!(tracker.count(ID_PANIC), 1);
        panic!("r10 GuardedUpgrade unwind tooth");
    }));
    assert!(caught.is_err());
    assert_eq!(tracker.count(ID_PANIC), 0);
    drop((raw2, http2));
}

/// R10 F4 / R12 F5 integration tooth through `attach::handle_route`: the
/// receive-loop guard stays held at the pre-drop barrier and drops to 0 only
/// after the barrier releases; the masked client Close echoes RFC 1000.
#[test]
fn r10_handle_stream_handoff_keeps_count_until_guarded_upgrade_drops() {
    use std::io::Write as _;
    const ID: u64 = 9_007_001;
    const BARRIER_KEY: &str = "cjEwLXQ1LWtleS0wMDAxMQ==";

    let sock_dir = short_uds_sock_dir("r10-t5");
    let mock_sock = sock_dir.join("hc.sock");
    let (mock_handle, _mock_state) = spawn_mock_agent_uds(&mock_sock);

    let server = BoundServer::bind("127.0.0.1:0").expect("bind r10-t5 BoundServer");
    let port = server.address().port();
    let mut shared = test_shared(&server);
    shared.token = Some("secret".to_string());
    shared.agent_socket = Some(mock_sock.clone());
    let shared = Arc::new(shared);

    let mut browser =
        std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect r10-t5 browser");
    browser.set_nodelay(true).expect("nodelay");
    browser
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    browser
        .write_all(
            format!(
                "GET /api/agents/t1/attach HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n\
                 Authorization: Bearer secret\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: {BARRIER_KEY}\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("write upgrade");

    let request = server.recv().expect("recv attach request");
    let tracker = Arc::new(ConnectionInFlight::new());
    let guarded = GuardedRequest::test_wrap_tracked(request, &tracker, ID);
    assert_eq!(tracker.count(ID), 1);

    let drain_barrier = super::attach::test_install_prefix_drain_barrier(BARRIER_KEY);
    super::attach::handle_route(guarded, "/api/agents/t1/attach", "", &shared)
        .expect("handle_route spawns serve-attach");
    assert!(drain_barrier.wait_entered(Duration::from_secs(10)));
    assert_eq!(tracker.count(ID), 1);

    let head_text = read_upgrade_head(&mut browser, "r10-t5");
    assert!(head_text.starts_with("HTTP/1.1 101"), "{head_text}");
    assert!(!head_text.contains("X-Spawn-Upgrade-Grant"), "{head_text}");
    assert!(
        head_text
            .to_ascii_lowercase()
            .contains("sec-websocket-accept: 3jp25yigqs96obafs1+gfzlmktq="),
        "{head_text}"
    );

    browser
        .write_all(&[0x88_u8, 0x80, 0x12, 0x34, 0x56, 0x78])
        .expect("write masked Close");
    let _ = browser.flush();
    drain_barrier.release();
    assert!(r10_wait_count(&tracker, ID, 0, Duration::from_secs(10)));
    assert_eq!(tracker.count(ID), 0);

    let tail = read_to_eof_within(&mut browser, Duration::from_secs(10));
    assert!(
        tail.windows(4).any(|w| w == [0x88, 0x02, 0x03, 0xE8]),
        "RFC 1000 close echo missing; tail={tail:?}"
    );

    drop(browser);
    stop_mock_agent_uds(&mock_sock);
    mock_handle.join().expect("mock UDS joined");
    drop(server);
}

/// R12 F1 + F2 overflow tooth: with 64 unconfirmed fillers and `fail_spawn`,
/// item 65 carrying a direct-bridge-EOF tooth is reaped inline in `< 150 ms`
/// while all 64 fillers survive untouched.
#[test]
fn r11_full_shed_queue_overflow_direct_bridge_eof_does_not_block() {
    const ID_FILLER_BASE: u64 = 9_011_000;
    const ID_ITEM65: u64 = 9_011_065;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r11 server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());
    let mut busy = BusyRefusals::default();
    busy.shed_reaper.fail_spawn = true;

    let (mut clients, real_aborts) = fill_unconfirmed_shed_queue(
        &server,
        port,
        &tracker,
        &mut busy.shed_reaper,
        ID_FILLER_BASE,
        "/api/r11-overflow-filler",
    );
    assert!(busy.shed_reaper.threads.is_empty());

    let (client65, request65, real_abort65) =
        r10_lazy_request(&server, port, "/api/r11-overflow-item65");
    clients.push(client65);
    let guarded65 = GuardedRequest::test_wrap_tracked(request65, &tracker, ID_ITEM65);
    let tooth65 = real_abort65.test_unresponsive_with_bridge(ID_ITEM65);

    let watchdog = SeverWatchdog::spawn(real_abort65.clone(), Duration::from_millis(500));
    let shed_start = Instant::now();
    busy.shed(guarded65, &tooth65, "r11-overflow-direct-eof");
    let shed_elapsed = shed_start.elapsed();
    assert!(!watchdog.finish(), "500 ms r11 watchdog must not fire");
    assert!(shed_elapsed < Duration::from_millis(150), "took {shed_elapsed:?}");
    assert!(tooth65.bridge_eof());
    assert_eq!(tracker.count(ID_ITEM65), 0);
    assert_eq!(busy.shed_reaper.queue_len(), MAX_SHED_QUEUE);
    assert!((0..MAX_SHED_QUEUE).all(|i| tracker.count(ID_FILLER_BASE + i as u64) == 1));

    let _ = real_abort65.abort_within(Duration::from_secs(5));
    scale_sever_and_drain_reaper(
        &mut busy.shed_reaper,
        &tracker,
        &real_aborts,
        ID_FILLER_BASE..(ID_FILLER_BASE + MAX_SHED_QUEUE as u64),
        true,
        "r11",
    );
    drop((clients, busy, server));
}

/// R13 F3(a): a pre-severed bridge-less gate (`bridge_eof == false`) is NOT
/// confirmed EOF and must be parked rather than inline-reaped.
#[test]
fn r13_shed_severed_bridge_less_gate_is_not_confirmed_eof() {
    const ID_F3A: u64 = 9_013_001;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r13 f3a server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());
    let mut busy = BusyRefusals::default();
    busy.shed_reaper.fail_spawn = true;

    let (client, request, real_abort) =
        r10_lazy_request(&server, port, "/api/r13-f3a-severed-bridge-less");
    let guarded = GuardedRequest::test_wrap_tracked(request, &tracker, ID_F3A);
    let tooth = TransportAbort::test_severed_bridge_less(ID_F3A);
    assert!(tooth.abort_within(Duration::from_millis(50)));
    assert!(!tooth.bridge_eof());
    assert!(!tooth.ensure_bridge_eof());

    let shed_start = Instant::now();
    busy.shed(guarded, &tooth, "r13-f3a-severed-bridge-less");
    assert!(shed_start.elapsed() < Duration::from_millis(500));
    assert_eq!(busy.shed_reaper.queue_len(), 1);
    assert_eq!(tracker.count(ID_F3A), 1);
    assert!(!tooth.bridge_eof());

    assert!(real_abort.abort_within(Duration::from_secs(5)));
    busy.shed_reaper.fail_spawn = false;
    busy.shed_reaper.ensure_reaper_capacity();
    assert!(r10_wait_count(&tracker, ID_F3A, 0, Duration::from_secs(15)));
    assert!(busy.shed_reaper.close_by(Instant::now() + Duration::from_secs(10)));
    drop((client, busy, server));
}

/// R13 F2: with 64 unconfirmed fillers, a 65th unconfirmed `busy.shed` never
/// pushes `waiting.len() > 64`; spawned reapers pop slots and admit it.
#[test]
fn r13_shed_full_unconfirmed_queue_caps_at_64_and_unblocks_on_pop() {
    const ID_F2_BASE: u64 = 9_013_100;
    const ID_F2_ITEM65: u64 = 9_013_165;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r13 f2 server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());
    let mut busy = BusyRefusals::default();

    let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stop_monitor = Arc::new(AtomicBool::new(false));
    let (mon_shared, peak_m, stop_m) = (
        Arc::clone(&busy.shed_reaper.shared),
        Arc::clone(&peak),
        Arc::clone(&stop_monitor),
    );
    let monitor = std::thread::spawn(move || {
        while !stop_m.load(AtomicOrdering::Relaxed) {
            let len = mon_shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waiting
                .len();
            peak_m.fetch_max(len, AtomicOrdering::Relaxed);
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    std::thread::sleep(Duration::from_millis(30));

    let (mut clients, mut real_aborts) = fill_unconfirmed_shed_queue(
        &server,
        port,
        &tracker,
        &mut busy.shed_reaper,
        ID_F2_BASE,
        "/api/r13-f2-filler",
    );

    let (client65, request65, real_abort65) =
        r10_lazy_request(&server, port, "/api/r13-f2-item65");
    clients.push(client65);
    real_aborts.push(real_abort65);
    let guarded65 = GuardedRequest::test_wrap_tracked(request65, &tracker, ID_F2_ITEM65);
    let tooth65 = TransportAbort::test_unresponsive(ID_F2_ITEM65);

    let shed_start = Instant::now();
    busy.shed(guarded65, &tooth65, "r13-f2-full-unconfirmed-cap");
    assert!(shed_start.elapsed() < Duration::from_secs(2));

    stop_monitor.store(true, AtomicOrdering::Release);
    monitor.join().expect("monitor thread joined");
    let peak_seen = peak.load(AtomicOrdering::Acquire);
    assert_eq!(peak_seen, MAX_SHED_QUEUE, "peak={peak_seen}");
    assert!(busy.shed_reaper.queue_len() <= MAX_SHED_QUEUE);
    assert!((0..MAX_SHED_QUEUE).all(|i| tracker.count(ID_F2_BASE + i as u64) == 1));
    assert_eq!(tracker.count(ID_F2_ITEM65), 1);

    scale_sever_and_drain_reaper(
        &mut busy.shed_reaper,
        &tracker,
        &real_aborts,
        ID_F2_BASE..(ID_F2_ITEM65 + 1),
        false,
        "r13-f2",
    );
    drop((clients, busy, server));
}

/// R14 M2 tooth (a): at cap 64 with `fail_spawn = true`, a halted tooth door
/// exits the cap loop inside 300 ms and abandons item 65 without growing > 64.
#[test]
fn r14_shed_full_unconfirmed_queue_exits_promptly_on_door_halt() {
    const ID_R14A_BASE: u64 = 9_014_100;
    const ID_R14A_ITEM65: u64 = 9_014_165;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r14 m2a server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());
    let mut busy = BusyRefusals::default();
    busy.shed_reaper.fail_spawn = true;

    let (mut clients, mut real_aborts) = fill_unconfirmed_shed_queue(
        &server,
        port,
        &tracker,
        &mut busy.shed_reaper,
        ID_R14A_BASE,
        "/api/r14-m2a-filler",
    );

    let (client65, request65, real_abort65) =
        r10_lazy_request(&server, port, "/api/r14-m2a-item65");
    clients.push(client65);
    real_aborts.push(real_abort65);
    let guarded65 = GuardedRequest::test_wrap_tracked(request65, &tracker, ID_R14A_ITEM65);
    let tooth65 = TransportAbort::test_unresponsive(ID_R14A_ITEM65);
    tooth65.test_halt_door();
    assert!(tooth65.door_halted());

    let shed_start = Instant::now();
    busy.shed(guarded65, &tooth65, "r14-m2a-halt-door-full-cap");
    assert!(shed_start.elapsed() < Duration::from_millis(300));
    assert_eq!(busy.shed_reaper.queue_len(), MAX_SHED_QUEUE);
    assert_eq!(tracker.count(ID_R14A_ITEM65), 1);
    assert!((0..MAX_SHED_QUEUE).all(|i| tracker.count(ID_R14A_BASE + i as u64) == 1));

    scale_sever_and_drain_reaper(
        &mut busy.shed_reaper,
        &tracker,
        &real_aborts,
        ID_R14A_BASE..(ID_R14A_BASE + MAX_SHED_QUEUE as u64),
        false,
        "r14-m2a",
    );
    drop((clients, busy, server));
}

/// R14 M2 tooth (b): zero-worker `close_by` drains and abandons unconfirmed
/// items inside 300 ms, and standalone unconfirmed `ShedItem::drop` returns
/// immediately without blocking on the open lazy bridge.
#[test]
fn r14_shed_reaper_zero_worker_close_by_abandons_unconfirmed_without_hang() {
    const ID_R14B_QUEUED: u64 = 9_014_201;
    const ID_R14B_DROPPED: u64 = 9_014_202;
    let server = BoundServer::bind("127.0.0.1:0").expect("bind r14 m2b server");
    let port = server.address().port();
    let tracker = Arc::new(ConnectionInFlight::new());

    let (client_queued, request_queued, real_abort_queued) =
        r10_lazy_request(&server, port, "/api/r14-m2b-queued");
    let mut reaper = ShedReaper::new();
    reaper.fail_spawn = true;
    assert!(
        reaper
            .try_push_back(ShedItem {
                guarded: Some(GuardedRequest::test_wrap_tracked(
                    request_queued,
                    &tracker,
                    ID_R14B_QUEUED
                )),
                abort: TransportAbort::test_unresponsive(ID_R14B_QUEUED),
            })
            .is_ok()
    );
    assert_eq!(reaper.queue_len(), 1);
    assert!(!reaper.is_closed());

    let (client_dropped, request_dropped, real_abort_dropped) =
        r10_lazy_request(&server, port, "/api/r14-m2b-drop");
    let standalone = ShedItem {
        guarded: Some(GuardedRequest::test_wrap_tracked(
            request_dropped,
            &tracker,
            ID_R14B_DROPPED,
        )),
        abort: TransportAbort::test_unresponsive(ID_R14B_DROPPED),
    };

    let close_start = Instant::now();
    assert!(!reaper.close_by(Instant::now() + Duration::from_millis(50)));
    assert!(close_start.elapsed() < Duration::from_millis(300));
    assert_eq!(reaper.queue_len(), 0);
    assert!(reaper.is_closed());

    let t = Instant::now();
    drop(reaper);
    assert!(t.elapsed() < Duration::from_millis(300));
    let t = Instant::now();
    drop(standalone);
    assert!(t.elapsed() < Duration::from_millis(300));

    assert!(real_abort_queued.abort_within(Duration::from_secs(5)));
    assert!(real_abort_dropped.abort_within(Duration::from_secs(5)));
    drop((client_queued, client_dropped, server));
}
