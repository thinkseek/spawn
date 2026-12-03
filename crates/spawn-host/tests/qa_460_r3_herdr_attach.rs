//! Independent Seed QA R3 for PR #460 (issue #452 PR 2A): black-box tests
//! for [`spawn_host::herdr_global::HerdrAttachStream`] against a scripted
//! fake `herdr-core` Unix socket.
//!
//! These tests exercise the framed attach transport directly (no `spawn
//! serve`): the hello/attach handshake, channel/kind filtering, exact
//! `Data`/`Resize`/`Close` mapping, viewer→core CREDIT/CLOSE framing, the
//! redaction + control-escaping + bounding of JSON-RPC refusal text, and the
//! fail-closed truncated-frame error. Everything is std-only, hermetic and
//! parallel-safe: each test binds its own socket under a unique directory and
//! removes it on drop.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use spawn_host::herdr_global::{
    DiscoveryScope, GlobalErrorKind, HerdrAttachFrame, HerdrAttachStream, HerdrGlobalClient,
};

// Wire constants mirrored from `crates/spawn-host/src/herdr_global.rs`.
const WIRE_DATA: u8 = 0;
const WIRE_CREDIT: u8 = 1;
const WIRE_CLOSE: u8 = 2;
const WIRE_RESIZE: u8 = 3;
const WIRE_HEADER_LEN: usize = 9;

const RUN_ROOT: &str = "/data01/tmp/qa460-r3-run/host";

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Script {
    /// Handshake reply then a mixed sequence of frames on channel 7 plus
    /// frames that must be skipped (other channel / unknown kind).
    Frames,
    /// JSON-RPC error carrying a credential and raw control escapes.
    RpcError,
    /// JSON-RPC error with a 600-char message (bounding check).
    RpcErrorLong,
    /// Valid reply then a partial 5-byte wire header followed by EOF.
    Truncate,
    /// Valid reply then silence; the client drives outbound frames/drop.
    Idle,
    /// One-shot `terminal.get` JSON-RPC refusal (no hello/attach) carrying a
    /// credential, JSON-escaped controls and a long padding run (P2-4).
    TerminalGetRefusal,
    /// R7 t30: valid hello/attach handshake and attach reply, then the peer
    /// never reads another byte. The client queues a multi-MiB CREDIT backlog
    /// and drops; the R7 bounded Drop flush must return within the 200 ms
    /// budget instead of blocking on the full UDS send buffer.
    StalledDrop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecFrame {
    channel: u32,
    kind: u8,
    payload: Vec<u8>,
}

fn unique_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(RUN_ROOT).join(format!("{tag}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create host qa run dir");
    dir
}

fn wire_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    let length = u32::try_from(payload.len()).expect("wire payload fits u32");
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn read_wire_frame<R: Read>(reader: &mut R) -> std::io::Result<(u32, u8, Vec<u8>)> {
    let mut header = [0_u8; WIRE_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let channel = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let kind = header[4];
    let length = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload)?;
    Ok((channel, kind, payload))
}

fn record_loop<R: Read>(reader: R, records: &Arc<Mutex<Vec<RecFrame>>>) {
    let mut reader = reader;
    while let Ok((channel, kind, payload)) = read_wire_frame(&mut reader) {
        records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(RecFrame {
                channel,
                kind,
                payload,
            });
    }
}

fn attach_reply(channel: u32) -> Vec<u8> {
    wire_frame(
        0,
        WIRE_DATA,
        format!(r#"{{"jsonrpc":"2.0","id":1,"result":{{"channel":{channel},"resize_notifications":true}}}}"#)
            .as_bytes(),
    )
}

/// R7 t30 peer script: answer the attach handshake once, then never read
/// another byte and never close. The client's multi-MiB outbound backlog
/// fills the AF_UNIX buffers, so the R7 bounded `Drop` must hit its 200 ms
/// write timeout and return instead of blocking the test thread. The caller
/// runs this on a detached per-connection thread; the park is intentionally
/// leaked until the test process exits (one t30 per binary).
fn run_stalled_drop_peer(stream: &mut UnixStream) -> std::io::Result<()> {
    stream.write_all(&attach_reply(7))?;
    stream.flush()?;
    loop {
        thread::sleep(Duration::from_millis(200));
    }
}

fn handle_fake_conn(mut stream: UnixStream, records: &Arc<Mutex<Vec<RecFrame>>>, script: Script) {
    let outcome: std::io::Result<()> = (|| {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut hello = String::new();
        let read = reader.read_line(&mut hello)?;
        // One-shot JSON-RPC (`terminal.get`) from `check_observe_allowed`:
        // no hello/framed handshake follows.
        if !hello.contains("\"method\":\"hello\"") {
            assert_eq!(
                script,
                Script::TerminalGetRefusal,
                "unexpected one-shot RPC on script {script:?}: {hello:?}"
            );
            // `\\n` / `\\t` / `\\u001b` here are the two JSON-escape bytes
            // the fake writes; serde parses them into real controls.
            let padding = "Z".repeat(600);
            let reply = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32000,\
                 \"data\":{{\"kind\":\"busy\"}},\
                 \"message\":\"terminal.get refused Authorization: Bearer \
                 qa460R3HOSTGETSECRET4kQ1mX8\\nsecond\\tline\\u001b[31mRED {padding}\"}}}}\n"
            );
            stream.write_all(reply.as_bytes())?;
            stream.flush()?;
            return Ok(());
        }
        assert!(
            read > 0 && hello.contains("\"method\":\"hello\""),
            "hello line: {hello:?}"
        );
        assert!(
            hello.contains("\"framed\":true"),
            "hello framed flag: {hello:?}"
        );
        stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"framed\":true}}\n")?;
        stream.flush()?;

        let (channel, kind, payload) = read_wire_frame(&mut reader)?;
        assert_eq!(channel, 0, "attach request on channel 0");
        assert_eq!(kind, WIRE_DATA, "attach request is DATA");
        let attach = String::from_utf8_lossy(&payload);
        assert!(
            attach.contains("terminal.attach"),
            "attach method: {attach}"
        );
        assert!(
            attach.contains("\"terminal\":\"qa460host\""),
            "terminal name: {attach}"
        );
        assert!(
            attach.contains("\"observe\":true"),
            "observe flag: {attach}"
        );

        match script {
            Script::Frames => {
                stream.write_all(&attach_reply(7))?;
                // A frame for another channel must be drained and skipped.
                stream.write_all(&wire_frame(99, WIRE_DATA, b"other-channel"))?;
                // An unknown future kind on our channel is skipped too.
                stream.write_all(&wire_frame(7, 9, b"future-kind"))?;
                let resize = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"OUTPUT-ONE"))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"OUTPUT-TWO"))?;
                stream.write_all(&wire_frame(7, WIRE_CLOSE, b"done-reason"))?;
                stream.flush()?;
                record_loop(reader, records);
            }
            Script::RpcError => {
                // JSON string escapes: \\n / \\t / \\u001b are JSON escapes
                // that serde parses into real control characters in the
                // error message the production code must redact/escape.
                let error = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32000,\"data\":{\"kind\":\"busy\"},\"message\":\"attach failed Authorization: Bearer qa460R3HOSTSECRET9fK2mX7\\nsecond\\tline\\u001b[31mRED\"}}";
                stream.write_all(&wire_frame(0, WIRE_DATA, error))?;
                stream.flush()?;
                record_loop(reader, records);
            }
            Script::RpcErrorLong => {
                let long = "X".repeat(600);
                let error = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32000,\"data\":{{\"kind\":\"invalid_params\"}},\"message\":\"{long}\"}}}}"
                );
                stream.write_all(&wire_frame(0, WIRE_DATA, error.as_bytes()))?;
                stream.flush()?;
                record_loop(reader, records);
            }
            Script::Truncate => {
                stream.write_all(&attach_reply(7))?;
                stream.flush()?;
                // Only the first 5 of the 9-byte wire header for a channel-7
                // RESIZE frame, then EOF (drop at closure end).
                stream.write_all(&[7_u8, 0, 0, 0, WIRE_RESIZE])?;
                stream.flush()?;
            }
            Script::Idle => {
                stream.write_all(&attach_reply(7))?;
                stream.flush()?;
                record_loop(reader, records);
            }
            Script::StalledDrop => {
                // Complete the handshake reply, then park non-reading (see
                // `run_stalled_drop_peer` for the buffer-fill contract).
                run_stalled_drop_peer(&mut stream)?;
            }
            Script::TerminalGetRefusal => {
                // The refusal is served on the one-shot JSON-RPC branch
                // above and returns before the hello/attach handshake; if a
                // hello connection ever carries this script, drain it.
                record_loop(reader, records);
            }
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        eprintln!("qa460-r3 host fake herdr connection ended: {error}");
    }
}

struct FakeHerdr {
    dir: PathBuf,
    sock: PathBuf,
    records: Arc<Mutex<Vec<RecFrame>>>,
    _listener: UnixListener,
}

impl FakeHerdr {
    fn start(tag: &str, script: Script) -> Self {
        let dir = unique_dir(tag);
        let sock = dir.join("h.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind fake herdr socket");
        let accept_listener = listener.try_clone().expect("clone listener");
        let records = Arc::new(Mutex::new(Vec::new()));
        let accept_records = Arc::clone(&records);
        thread::Builder::new()
            .name("qa460-r3-host-fake-accept".to_string())
            .spawn(move || {
                while let Ok((stream, _)) = accept_listener.accept() {
                    let records = Arc::clone(&accept_records);
                    thread::spawn(move || handle_fake_conn(stream, &records, script));
                }
            })
            .expect("spawn accept thread");
        Self {
            dir,
            sock,
            records,
            _listener: listener,
        }
    }

    fn socket(&self) -> &PathBuf {
        &self.sock
    }

    fn records(&self) -> Vec<RecFrame> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn wait_records<F>(&self, timeout: Duration, mut predicate: F) -> bool
    where
        F: FnMut(&[RecFrame]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate(&self.records()) {
                return true;
            }
            if Instant::now() >= deadline {
                return predicate(&self.records());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for FakeHerdr {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn poll_frame_until<F>(
    stream: &mut HerdrAttachStream,
    timeout: Duration,
    mut predicate: F,
) -> HerdrAttachFrame
where
    F: FnMut(&HerdrAttachFrame) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        match stream.poll_frame() {
            Ok(Some(frame)) => {
                if predicate(&frame) {
                    return frame;
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => panic!("unexpected poll_frame error: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for expected frame"
        );
    }
}

fn poll_frame_error(
    stream: &mut HerdrAttachStream,
    timeout: Duration,
) -> spawn_host::herdr_global::GlobalHerdrError {
    let deadline = Instant::now() + timeout;
    loop {
        match stream.poll_frame() {
            Ok(Some(frame)) => panic!("expected error, got frame {frame:?}"),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => return error,
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for poll error"
        );
    }
}

#[test]
fn host_attach_maps_frames_and_frames_credit_close() {
    let fake = FakeHerdr::start("frames", Script::Frames);
    let mut attach = HerdrAttachStream::open(fake.socket(), "qa460host", 80, 24)
        .expect("framed attach handshake");
    assert_eq!(attach.channel(), 7);
    assert!(attach.resize_notifications());

    // The other-channel DATA and unknown-kind frame are skipped inside the
    // decoder; the first delivered frame is the channel-7 RESIZE.
    let frame = poll_frame_until(&mut attach, Duration::from_secs(15), |f| {
        matches!(
            f,
            HerdrAttachFrame::Resize {
                cols: 120,
                rows: 40
            }
        )
    });
    assert!(matches!(
        frame,
        HerdrAttachFrame::Resize {
            cols: 120,
            rows: 40
        }
    ));
    assert!(matches!(
        poll_frame_until(&mut attach, Duration::from_secs(15), |f| matches!(
            f, HerdrAttachFrame::Data(b) if b == b"OUTPUT-ONE"
        )),
        HerdrAttachFrame::Data(_)
    ));
    assert!(matches!(
        poll_frame_until(&mut attach, Duration::from_secs(15), |f| matches!(
            f, HerdrAttachFrame::Data(b) if b == b"OUTPUT-TWO"
        )),
        HerdrAttachFrame::Data(_)
    ));
    assert!(matches!(
        poll_frame_until(&mut attach, Duration::from_secs(15), |f| matches!(
            f, HerdrAttachFrame::Close(reason) if reason == b"done-reason"
        )),
        HerdrAttachFrame::Close(_)
    ));

    // CREDIT framing: 4-byte little-endian payload on the negotiated channel.
    attach.queue_credit(0);
    assert!(!attach.outbound_pending(), "zero credit is a no-op");
    attach.queue_credit(0x0403_0201);
    assert!(attach.outbound_pending());
    assert!(attach.flush_outbound().expect("flush credit"));
    assert!(!attach.outbound_pending());

    // CLOSE is idempotent: queueing twice encodes exactly one frame.
    attach.queue_close();
    attach.queue_close();
    assert!(attach.flush_outbound().expect("flush close"));

    let saw = fake.wait_records(Duration::from_secs(15), |records| {
        records.iter().any(|r| {
            r.channel == 7 && r.kind == WIRE_CREDIT && r.payload == 0x0403_0201_u32.to_le_bytes()
        }) && records
            .iter()
            .filter(|r| r.channel == 7 && r.kind == WIRE_CLOSE)
            .count()
            == 1
    });
    assert!(
        saw,
        "fake herdr did not record exact CREDIT + single CLOSE: {:?}",
        fake.records()
    );

    drop(attach);
    // Give the server-side recorder a moment to observe EOF, then assert the
    // Drop fallback did not append a second CLOSE (close_queued was set).
    thread::sleep(Duration::from_millis(200));
    let closes = fake
        .records()
        .iter()
        .filter(|r| r.channel == 7 && r.kind == WIRE_CLOSE)
        .count();
    assert_eq!(closes, 1, "exactly one ch7 CLOSE on the wire, got {closes}");
}

#[test]
fn host_attach_rpc_error_redacts_escapes_and_classifies() {
    let fake = FakeHerdr::start("rpc-error", Script::RpcError);
    let error = HerdrAttachStream::open(fake.socket(), "qa460host", 80, 24)
        .expect_err("JSON-RPC error must fail open");
    assert_eq!(
        error.kind,
        GlobalErrorKind::StateConflict,
        "busy maps to StateConflict"
    );
    let message = &error.message;
    assert!(
        message.contains("herdr-core terminal.attach refused (busy)"),
        "mapped message: {message}"
    );
    assert!(
        !message.contains("qa460R3HOSTSECRET9fK2mX7"),
        "raw credential leaked through bounded_attach_text: {message}"
    );
    assert!(
        message.contains("[redacted]"),
        "redaction marker missing: {message}"
    );
    assert!(
        !message.contains('\n'),
        "raw LF survived escaping: {message:?}"
    );
    assert!(
        !message.contains('\t'),
        "raw TAB survived escaping: {message:?}"
    );
    assert!(
        !message.contains('\u{1b}'),
        "raw ESC survived escaping: {message:?}"
    );
    assert!(
        message.contains("\\n"),
        "LF not backslash-escaped: {message:?}"
    );
    assert!(
        message.contains("\\t"),
        "TAB not backslash-escaped: {message:?}"
    );
    assert!(
        message.contains("\\u001b"),
        "ESC not \\u001b-escaped: {message:?}"
    );
}

#[test]
fn host_attach_rpc_error_message_is_bounded() {
    let fake = FakeHerdr::start("rpc-long", Script::RpcErrorLong);
    let error = HerdrAttachStream::open(fake.socket(), "qa460host", 80, 24)
        .expect_err("long JSON-RPC error must fail open");
    assert_eq!(error.kind, GlobalErrorKind::InvalidParams);
    let prefix = "herdr-core terminal.attach refused (invalid_params): ";
    assert!(
        error.message.starts_with(prefix),
        "unexpected mapped prefix: {:?}",
        error.message
    );
    assert!(
        error.message.ends_with("..."),
        "truncation marker missing: {:?}",
        error.message
    );
    // Prefix + at most 256 kept payload chars + the 3-char "..." marker.
    assert_eq!(
        error.message.chars().count(),
        prefix.chars().count() + 256 + 3,
        "error message not bounded exactly: {} chars",
        error.message.chars().count()
    );
    assert_eq!(
        error.message.chars().filter(|c| *c == 'X').count(),
        256,
        "exactly 256 payload chars must be kept"
    );
}

#[test]
fn host_attach_truncated_frame_fails_cleanly() {
    let fake = FakeHerdr::start("truncate", Script::Truncate);
    let mut attach = HerdrAttachStream::open(fake.socket(), "qa460host", 80, 24)
        .expect("handshake completes before the truncated frame");
    let error = poll_frame_error(&mut attach, Duration::from_secs(15));
    assert!(
        error.message.contains("truncated frame"),
        "expected truncation error, got: {}",
        error.message
    );
    assert!(
        error.message.contains("(5 buffered byte(s))"),
        "expected buffered-byte count, got: {}",
        error.message
    );
    // Dropping the stream after a protocol error must not panic.
    drop(attach);
}

#[test]
fn host_attach_drop_fallback_emits_boundary_close() {
    let fake = FakeHerdr::start("drop-close", Script::Idle);
    let attach =
        HerdrAttachStream::open(fake.socket(), "qa460host", 80, 24).expect("attach for drop test");
    // No explicit queue_close: Drop's blocking fallback must write exactly
    // one standalone channel-7 CLOSE at the wire boundary.
    drop(attach);
    let saw = fake.wait_records(Duration::from_secs(15), |records| {
        records
            .iter()
            .filter(|r| r.channel == 7 && r.kind == WIRE_CLOSE)
            .count()
            == 1
    });
    assert!(
        saw,
        "Drop fallback CLOSE not observed: {:?}",
        fake.records()
    );
    let data_frames = fake
        .records()
        .iter()
        .filter(|r| r.channel == 7 && r.kind == WIRE_DATA)
        .count();
    assert_eq!(data_frames, 0, "observer must never send channel-7 DATA");
}

// === t18-host: `terminal.get` refusal is redacted/bounded at the gate =======

#[test]
fn host_check_observe_allowed_terminal_get_refusal_is_redacted_and_bounded() {
    let fake = FakeHerdr::start("terminal-get-refusal", Script::TerminalGetRefusal);
    let client = HerdrGlobalClient::at_socket(fake.socket().clone());
    let error = client
        .check_observe_allowed("qa460host", DiscoveryScope::SpawnManagedOnly)
        .expect_err("terminal.get refusal must propagate as a GlobalHerdrError");

    assert_eq!(
        error.kind,
        GlobalErrorKind::StateConflict,
        "data.kind=busy maps to StateConflict"
    );
    let message = &error.message;
    assert!(
        message.contains("herdr-core terminal.get refused (busy)"),
        "mapped terminal.get message: {message}"
    );
    assert!(
        !message.contains("qa460R3HOSTGETSECRET4kQ1mX8"),
        "raw terminal.get credential leaked: {message}"
    );
    assert!(
        message.contains("[redacted]"),
        "redaction marker missing on terminal.get path: {message}"
    );
    assert!(
        !message.contains('\n') && !message.contains('\t') && !message.contains('\u{1b}'),
        "raw control byte survived terminal.get sanitization: {message:?}"
    );
    assert!(
        message.contains("\\n") && message.contains("\\t") && message.contains("\\u001b"),
        "control escapes missing on terminal.get path: {message:?}"
    );
    // The 600-char padding must be cut to the 256-char budget plus marker;
    // the outer `herdr-core terminal.get refused (busy): ` prefix is 40 chars.
    let prefix = "herdr-core terminal.get refused (busy): ";
    assert!(
        message.chars().count() <= prefix.chars().count() + 256 + 3,
        "terminal.get refusal not bounded: {} chars",
        message.chars().count()
    );
    assert!(
        !message.contains(&"Z".repeat(400)),
        "long refusal padding survived bounding: {message}"
    );
}

// === R7 Seed QA (head 6c5afa59): bounded Drop flush against a stalled peer ===

#[test]
fn host_attach_r7_drop_bounds_stalled_nonreading_peer() {
    // Black-box mirror of the author's
    // `r7_herdr_attach_stream_drop_bounds_blocking_flush_to_timeout`, but
    // driven through the real `HerdrAttachStream::open` handshake against a
    // scripted fake herdr that replies once and then never reads.
    let fake = FakeHerdr::start("r7-drop-stall", Script::StalledDrop);
    let mut attach = HerdrAttachStream::open(fake.socket(), "qa460host", 80, 24)
        .expect("r7 framed attach handshake against the stalled peer");
    assert_eq!(attach.channel(), 7);

    // 300_000 CREDIT frames x (9-byte header + 4-byte payload) = 3.9 MB of
    // encoded outbound backlog, far above the ~229 KiB default AF_UNIX send
    // buffer. Each queue call only appends to the userspace buffer.
    for _ in 0..300_000 {
        attach.queue_credit(1);
    }
    assert!(
        attach.outbound_pending(),
        "credits must be queued before flushing"
    );

    // The non-blocking flush accepts only what the full UDS buffers allow and
    // returns Ok(false) on WouldBlock; the large tail stays queued.
    let mut flushed_any = false;
    for _ in 0..8 {
        let fully_flushed = attach
            .flush_outbound()
            .expect("partial non-blocking flush against a stalled peer");
        flushed_any = true;
        if fully_flushed {
            break;
        }
    }
    assert!(flushed_any, "flush_outbound must run at least once");
    assert!(
        attach.outbound_pending(),
        "a multi-MiB backlog cannot fully drain into a non-reading peer"
    );

    // R7 P2-7: Drop switches to blocking and runs `write_all_until` with a
    // fresh 200 ms SO_SNDTIMEO per write. With the peer never reading, the
    // tail write times out and Drop returns ~0.2 s instead of blocking the
    // test thread indefinitely. The 2 s ceiling is 10x the budget and stays
    // flake-safe on a loaded parallel box; a removed bound would hang here.
    let started = Instant::now();
    drop(attach);
    let elapsed = started.elapsed();
    eprintln!("qa460-r3 t30 R7 bounded Drop elapsed: {elapsed:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "R7 Drop must be bounded by the 200 ms budget, got {elapsed:?}"
    );

    // Let the detached fake connection thread observe the client fd close,
    // then tear the fake down (its parked conn thread is intentionally leaked
    // until process exit, matching the script contract).
    thread::sleep(Duration::from_millis(50));
    drop(fake);
}
