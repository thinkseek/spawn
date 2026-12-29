//! Audit 44 regressions for the terminal bridge relay framing and runtime listener.

use std::collections::HashMap;
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::dbpool::PgPool;

fn test_session() -> Arc<NodeSession> {
    let (wake_tx, _wake_rx) = UnixStream::pair().unwrap();
    let (cmd_tx, _cmd_rx) = mpsc::channel();
    Arc::new(NodeSession {
        session_id: 1,
        node_id: "a".repeat(64),
        boot_id: "b".repeat(32),
        node_name: "node1".into(),
        cmd_tx,
        wake_tx: Mutex::new(wake_tx),
        write_mu: Mutex::new(()),
        stop: AtomicBool::new(false),
    })
}

#[test]
fn pump_stream_processes_back_to_back_max_input_frames_without_cap_trip() {
    let bridge = TerminalBridge::new();
    let (sock_gw, sock_admin) = UnixStream::pair().unwrap();
    sock_gw.set_nonblocking(true).unwrap();
    let (ws_gw, _ws_peer) = UnixStream::pair().unwrap();
    let stream_id = "s1".to_string();
    let mut state = NodeLoopState {
        inner: Arc::clone(&bridge.inner),
        session: test_session(),
        ws_sock: Box::new(ws_gw),
        ws_rx: WsDecoder::new(Vec::new()),
        ws_out: WsOutbox::new(),
        streams: HashMap::from([(
            stream_id.clone(),
            RelayStream {
                sock: Box::new(sock_gw),
                admin_rx: RxBuf::new(Vec::new()),
                admin_tx: VecDeque::new(),
                close_after_flush: false,
                interactive: true,
            },
        )]),
        pending_streams: HashMap::new(),
        dirty_tx_streams: Vec::new(),
        last_rx: Instant::now(),
        last_ping: Instant::now(),
    };
    let payload = vec![b'x'; MAX_ATTACH_INPUT_PAYLOAD];
    let mut wire = Vec::new();
    for _ in 0..5 {
        wire.extend_from_slice(&encode_herdr_wire(WIRE_DATA, &payload).unwrap());
    }
    let admin_keep = sock_admin;
    let mut admin_writer = admin_keep.try_clone().unwrap();
    let writer = thread::spawn(move || {
        admin_writer.write_all(&wire).unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.ws_out.frames.len() < 5 {
        state.pump_stream(&stream_id, true, false);
        assert!(
            state.streams.contains_key(&stream_id),
            "stream closed after {} frames",
            state.ws_out.frames.len()
        );
        assert!(Instant::now() < deadline, "frames stalled");
        thread::yield_now();
    }
    writer.join().unwrap();
    assert!(state.streams.contains_key(&stream_id));
    assert_eq!(state.ws_out.frames.len(), 5);
    assert!(matches!(state.ws_out.state, WsTxState::Open));
    drop(admin_keep);
}

#[test]
fn listener_alive_does_not_block_during_slow_listener_startup() {
    let entered = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&entered);
    let connector: crate::Connector = Arc::new(move || {
        flag.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(400));
        Err("database unavailable".to_string())
    });
    let pool = Arc::new(PgPool::with_acquire_timeout(
        connector,
        1,
        Duration::from_secs(2),
    ));
    let bridge = TerminalBridge::new().with_runtime(pool);
    let inner = Arc::clone(&bridge.inner);
    let listening = thread::spawn(move || inner.listen());
    let deadline = Instant::now() + Duration::from_secs(2);
    while !entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let alive = bridge.inner.listener_alive();
    let elapsed = started.elapsed();
    assert!(!alive);
    assert!(
        elapsed < Duration::from_millis(150),
        "listener_alive blocked for {elapsed:?}"
    );
    assert_eq!(listening.join().unwrap(), None);
}

#[test]
fn concurrent_listen_waiters_observe_real_startup_failure() {
    let entered = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&entered);
    let calls = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&calls);
    let connector: crate::Connector = Arc::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
        flag.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(300));
        Err("database unavailable".to_string())
    });
    let pool = Arc::new(PgPool::with_acquire_timeout(
        connector,
        1,
        Duration::from_secs(2),
    ));
    let bridge = TerminalBridge::new().with_runtime(pool);
    let inner = Arc::clone(&bridge.inner);
    let first = {
        let inner = Arc::clone(&inner);
        thread::spawn(move || inner.listen())
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while !entered.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    let waited = inner.listen();
    let elapsed = started.elapsed();
    assert_eq!(waited, None, "waiting caller must observe startup failure");
    assert!(
        elapsed >= Duration::from_millis(150),
        "concurrent wait returned before startup finished: {elapsed:?}"
    );
    assert_eq!(first.join().unwrap(), None);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(!inner.listener_alive());
}

#[test]
fn listener_startup_guard_resets_state_and_wakes_waiters_on_panic() {
    let startup = Arc::new((
        Mutex::new(super::runtime::ListenerStartup {
            generation: 1,
            completed: 0,
            succeeded: true,
        }),
        Condvar::new(),
    ));
    let listener = Mutex::new(ListenerState::Starting);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = super::runtime::ListenerStartupGuard {
            startup: Arc::clone(&startup),
            listener: &listener,
            mine: 1,
            committed: false,
        };
        panic!("simulated listener startup panic");
    }));
    assert!(panic.is_err());
    let wait = lock(&startup.0);
    assert_eq!((wait.completed, wait.succeeded), (1, false));
    assert!(matches!(*lock(&listener), ListenerState::None));
}

#[test]
fn listener_startup_wait_is_bounded_and_wakes_on_completion() {
    let startup = Arc::new((
        Mutex::new(super::runtime::ListenerStartup {
            generation: 1,
            completed: 0,
            succeeded: false,
        }),
        Condvar::new(),
    ));
    let started = Instant::now();
    assert!(
        super::runtime::wait_for_listener_start(
            lock(&startup.0),
            &startup.1,
            1,
            Duration::from_millis(25)
        )
        .is_none()
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    let waker_startup = Arc::clone(&startup);
    let waker = thread::spawn(move || {
        let mut wait = lock(&waker_startup.0);
        wait.completed = 1;
        wait.succeeded = true;
        waker_startup.1.notify_all();
    });
    let done = super::runtime::wait_for_listener_start(
        lock(&startup.0),
        &startup.1,
        1,
        Duration::from_secs(2),
    )
    .expect("waiters must wake when startup completes");
    assert!(done.succeeded);
    waker.join().unwrap();
}
