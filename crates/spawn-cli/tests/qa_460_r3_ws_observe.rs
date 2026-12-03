//! Independent Seed QA for PR #460 (issue #452 PR 2A): black-box
//! end-to-end acceptance of the observe-only WebSocket attach backend.
//! The t01-t18 R3/R4 suite was rebased onto the R5 author head
//! `112dd3784` (strict relay framing guard + single-sanitize attach error
//! path); t19-t21 add the R5 framing-cap / early-refusal / hostile
//! request-line teeth; t22-t25 add the R6 (`2b5e80a1`) parity hardening
//! teeth: upgrade-shaped ticket refusal + exact CL mismatch, the R6
//! framing-vector single-response matrix, HEAD 413 body suppression, and
//! the client half-close Close-before-EOF flush.
//!
//! Every test spawns a real `spawn serve` subprocess on an ephemeral port
//! with a scripted fake `herdr-core` Unix socket, mints a real `sv1` viewer
//! token through the CLI, and drives the raw HTTP/WS/UDS wire. The suite is
//! std-only, hermetic (no database connection from the test itself, per-test
//! temp dirs and sockets, `127.0.0.1:0`), and fully parallel: there is no
//! file-level mutex and each test owns its serve process, fake herdr, web
//! root and evidence directory.
//!
//! Coverage map (dispatch matrix):
//! - t01 ticket auth/origin fail-closed + `Content-Length: 0` keep-alive;
//! - t02 declared-body limits, headers-only oversize (no RST-before-read),
//!   and the R5 TE contract: every `Transfer-Encoding` ticket POST (small,
//!   keep-alive split, oversize, malformed chunk) is a terminal 411 +
//!   `Connection: close` before any chunk decoder or ticket mint;
//! - t03 address binding, 101 contract + grant absence, single-use replay,
//!   4-client race exactly one winner;
//! - t04 ticket TTL expiry (30 s);
//! - t05 upgrade header validation matrix, OWS/trailing-key/extra headers
//!   positive path, raw 101 never carries `X-Spawn-Upgrade-Grant`;
//! - t06 pipelined earlier HTTP response (with spoofed accept/grant body) +
//!   attach upgrade + pipelined Ping: ordering and byte integrity;
//! - t07 `MAX_UPGRADE_TAIL` flood fail-closed Severed, relay stays healthy;
//! - t08 observe data frames, ack→CREDIT accounting, Ping/Pong, invalid
//!   Text → 1008 and zero channel-7 DATA (stdin) bytes;
//! - t09 client Binary → 1008 with zero stdin bytes;
//! - t10 unmasked client frame → 1002;
//! - t11 oversized declared frame → 1009;
//! - t12 per-peer cap 4 → 503 while ordinary HTTP stays responsive, slot
//!   release and ticket reuse after the capacity refusal;
//! - t13 SIGTERM drains the active WS with 1012 at a frame boundary and the
//!   serve process exits 0;
//! - t14 truncated herdr stream → clean 1011 and serve stays healthy;
//! - t15 HTTP/1.1 keep-alive reuse on ONE connection after valid declared
//!   `Content-Length` bodies across `1..=4096`, with a marker GET and a
//!   second bounded ticket POST on the reused connection (the single-Bound
//!   double-bind trap). R5 makes every chunked ticket POST terminal 411, so
//!   the former chunked reuse rows are now refusal teeth in t02/t16;
//! - t16 a chunked ticket POST followed by a pipelined marker GET and a
//!   pipelined CL:0 ticket POST: the R5 TE gate answers terminal 411 with a
//!   literal wire `Connection: close`, the connection ends in order, and the
//!   pipelined follow-ups never produce a marker response or herdr contact;
//! - t17 stalled ticket-body worker release for BOTH the declared-`>4096`
//!   headers-only refusal (prompt 413 then server close) and a partial-body
//!   stall inside the cap (deadline teardown within the 5 s window), with the
//!   serve remaining responsive and zero herdr contact;
//! - t18 a `terminal.get` JSON-RPC refusal carrying a credential and raw
//!   control escapes plus a long message reaches the ticket answer only through
//!   `bounded_attach_text`: secret redacted, controls escaped, length bounded,
//!   and the secret absent from serve logs.
//! - t19 R5 relay framing guard over real TCP: giant/overflow CL values and
//!   `CL > 4 MiB` -> exact raw 413, duplicate conflicting CL and TE+CL ->
//!   raw 400, a `>64 KiB` header block -> raw 431, each with close + clean
//!   EOF and a healthy follow-up; one write pairing a valid marker GET with
//!   a giant-CL POST yields the marker 200 first, then the ordered raw 413;
//! - t20 early lazy-body refusals (401 Bearer / 403 Origin / 405 Allow) with
//!   a stalled CL:2048 body answer in under 1.5 s with terminal close, plus a
//!   body-free keep-alive CL:0 POST -> GET -> HEAD -> CL:0 POST sequence
//!   proving HEAD body suppression and no framing desync;
//! - t21 the hostile bare-LF request-target vector
//!   (`GET /api/session/x\nX-Injected:1 HTTP/1.1`) gets a clean 401, never
//!   hangs, and the injected marker appears in neither the response nor logs.
//! - t22 R6 ticket admission parity: a `Connection: upgrade` ticket POST
//!   (with a pipelined marker GET) gets the terminal 400 JSON
//!   (`ticket request does not accept Connection: upgrade`), literal
//!   `Connection: close`, exactly ONE status line on the wire and immediate
//!   EOF with no sentinel leak and zero herdr contact; and a declared
//!   `Content-Length: 4096` with a short body followed by client FIN trips
//!   the exact-length match arm -> terminal 400
//!   (`ticket request body length does not match Content-Length`).
//! - t23 R6 framing parity over real TCP: header lines carrying VT/FF or a
//!   spaced field name (`FieldName : 1`) fail before any bridge byte and
//!   come back as the EXACT relay raw 400 literal followed by EOF; the
//!   R6 chunk vectors (non-empty trailer `0\r\nX-Foo: bar\r\n\r\n`, bare
//!   CR in a chunk extension `1;x\ry\r\n`, whitespace final line) fail
//!   AFTER the TE header/`0\r\n` were forwarded (four-branch table
//!   branch 1), so the ticket TE gate owns the single terminal 411 and the
//!   wire carries exactly one response with no duplicate/synthetic 400;
//!   and a `Connection: close` marker GET pipelined with a VT header line
//!   yields only the marker 200 (branch 4, no second response).
//! - t24 R6 P2-4 HEAD parity: `HEAD /` with `Content-Length: 4194305`
//!   (4 MiB + 1) gets the raw 413 head declaring `Content-Length: 44` with
//!   ZERO body bytes and a clean EOF; the same giant CL on GET gets the
//!   full 44-byte JSON 413 body.
//! - t25 R6 P2-3 half-close: a WS observe session whose client sends a
//!   masked Close(1000) and immediately `shutdown(Write)` while the fake
//!   herdr has emitted RESIZE + queued DATA still receives the echoed
//!   Close frame (code 1000, empty reason) BEFORE clean EOF, the herdr
//!   records ch7 CLOSE and zero ch7 DATA (stdin); a second session that
//!   bare-FINs after draining output reaches prompt EOF without a hang.
//! - t26 R7 Expect-first latch: an unsupported `Expect: x-unknown` paired
//!   with a pipelined malformed header yields exactly ONE real tiny_http
//!   `417 Expectation Failed` status line + Content-Length: 0 + clean EOF
//!   (never an appended relay `400`), the empty/duplicate-Expect rows and
//!   a positive `Expect: 100-continue` marker GET all behave, and zero
//!   herdr contact occurs.
//! - t27 R7 CloseQueue::PreserveQueued on the graceful herdr arms: a
//!   herdr WIRE_CLOSE carrying `terminal connection closed` after two
//!   terminal DATA frames, and a clean herdr UDS EOF after one DATA frame,
//!   both deliver ready Text -> every queued Binary in order ->
//!   Close(1000, exact reason bytes) -> client echo -> clean EOF, with a
//!   recorded ch7 CLOSE and zero ch7 DATA.
//! - t28 R7 plain-client-FIN preservation under a deterministic backlog
//!   race: cap the client SO_RCVBUF, gate reads while a ~3 MiB herdr DATA
//!   burst queues (192 WS fragments), then bare `shutdown(Write)`; the
//!   client reassembles the full payload and only then receives
//!   Close(1000, `client closed read side`) before EOF.
//! - t29 R7 RequestLineInfo parity over real TCP: a leading-TAB `HEAD`
//!   with `Content-Length: 4194305` gets the exact relay raw 413 head
//!   (Content-Length: 44, zero body, clean EOF); a leading-space
//!   `HTTP/1.0` marker GET is accepted and served 200; `HTTP/1.9` gets
//!   exactly one hardcoded `HTTP/1.1 400` then EOF.
//! - t31 R8 P1-1 close-grace progress extension: a slow paced reader
//!   (capped SO_RCVBUF + 4 KiB/8 ms reads) drains a ~2 MiB queued burst
//!   for well over the fixed 2 s `CLOSE_GRACE` AFTER the fake herdr sends
//!   the terminal WIRE_CLOSE; the client still receives ready -> HEAD ->
//!   exact full 2 MiB pattern -> TAIL -> Close(1000, exact R8 reason) in
//!   order, echoes the Close and reaches clean EOF (on R7 the unextended
//!   anchor fires at 2 s and truncates the tail / drops the socket).
//! - t32 R8 P2-4 BusyRefusals per-conn isolation: the T32Park fake first
//!   completes the attach handshake for the 16 ticket-mint observability probes
//!   (the ticket POST itself runs `open_attach`), then the test arms a gate
//!   and 16 valid upgrade connections park their serve-request workers inside
//!   the scripted fake handshake (the armed T32Park never replies); one fill
//!   connection carries
//!   1024 pipelined GETs that fill the Workers queue (16 active + 1024
//!   queued = 1040) plus a 1025th probe that is shed O(1) and closes the
//!   fill conn; six parked conns each receive a pipelined excess A2 behind
//!   their held upgrade request and are shed (closed, never a 503), while
//!   a fresh idle conn B gets the exact queue-busy 503 promptly and the
//!   serve stays panic-free with no 50 ms abort-gate miss.
//! - t33 R9 P1-1 closing-session Ping suppression: after the fake's terminal
//!   WIRE_CLOSE (with an 800 ms pre-close settle for a deterministic
//!   Phase-A Ping/Pong parity exchange), the client floods masked Pings every
//!   25 ms WITHOUT echoing Close; the wire must contain ZERO Pong frames
//!   after the terminal Close, exactly one Close(1000, t33 reason), and clean
//!   EOF ~2 s after the Close (floor 1.5 s / ceiling 6 s `CLOSE_GRACE`
//!   backstop); the spammer sends >= 20 Pings and the serve stays healthy
//!   with a fresh ticket mint. On R8 the unconditional Ping arm answers every
//!   spam Ping and the Pong flushes renew the close anchor indefinitely.
//! - t34 R9 P1-2 lazy-body ShedReaper isolation: the t32 overload topology
//!   (16 T32Park holders pinning all workers, 1024-GET fill + probe barrier)
//!   is extended with a pipelined headers-only `Content-Length: 4096` POST
//!   A2 on one parked holder; that lazy bundle is shed via the live relay
//!   abort and moved to the off-receive-thread `"serve-shed"` reaper, so the
//!   holder front conn is severed within 6 s while unrelated fresh conns B/C
//!   still receive the exact `{"error":"busy: too many requests at once"}`
//!   503 within 3 s; no panic and no 50 ms abort-gate miss in serve stderr.
//! - t35 R10 F3 principal-deadline precedence over the close-grace path: a
//!   short-TTL (`--ttl 6s`) viewer mints a `ReadOnlyViewer` whose wall-clock
//!   deadline D is the token's whole-second `exp`; the scripted fake emits
//!   ready-driving RESIZE + marker DATA and gates its terminal WIRE_CLOSE on
//!   a test-computed wall target `D - 2350 ms`, so the close-grace anchor
//!   starts ~1.65 s before D and its 2 s backstop lands ~350 ms AFTER D. The
//!   client consumes the exact Close(1000, t35 reason), does not echo, and
//!   must then observe the R10 unified checkpoint's `ExpirePrincipal`
//!   teardown: the exact stderr marker `session deadline expired; resetting
//!   client` and a deadline-windowed `ConnectionReset` (SO_LINGER=0 RST on the
//!   real client socket), never a clean FIN/EOF from the grace-only return;
//!   a fresh long-TTL token still mints a ticket and the serve stays up.
//! - t36 R10 F4 handle_stream -> serve-attach GuardedRequest/GuardedUpgrade
//!   handoff lifetime under concurrency: phase A re-runs the t32 saturation
//!   barrier (16 T32Park workers pinned + 1024-GET fill/probe + six pipelined
//!   count>1 sheds + a fresh B 503 < 3 s) as the shared ConnectionInFlight
//!   backdrop; phase B on a fresh harness runs T36_HANDOFF_SESSIONS real
//!   ticket->WS attach sessions concurrently against the R10Handoff script
//!   (RESIZE + marker + exact Close), every one receiving ready -> marker ->
//!   Close(1000, t36 reason) in order and reaching EOF, with zero panic /
//!   handoff-error stderr and prompt thread/session teardown. The structural
//!   guard-move tooth itself is the Author R10 white-box
//!   `r10_guarded_upgrade_handoff_keeps_count_until_drop_*` pair.
//! - t37 R10 F1/F2 capped ShedReaper pool + bounded shutdown under a 16-conn
//!   lazy flood: the t32 park/fill barrier is extended so ALL 16 parked holder
//!   conns receive a pipelined headers-only `Content-Length: 65536` lazy
//!   POST; a `/proc/<pid>/task/*/comm` sampler records the peak number of
//!   `serve-shed-*` threads (must be <= SHED_REAPERS=4); four concurrent
//!   fresh observers B/C/D/E each get the exact busy 503 < 3 s throughout;
//!   every lazy holder conn is severed within 8 s with zero 503 bytes and no
//!   panic / 50 ms abort-gate miss; then SIGTERM must exit the serve within
//!   12 s (bounded `close_by` detach + drain wait, no unbounded reaper join).
//!   The 64-entry eviction and `fail_spawn` park branches are not black-box
//!   injectable through the real abort-sever path and stay covered by the
//!   Author R10 state-machine unit teeth.
//! - t38 R11 F3 black-box tooth: a real `spawn serve` whose `HC_SOCKET`
//!   points at a test-owned rustix AF_UNIX listener with `listen(1)` and a
//!   prefilled, never-accepted backlog. The ticket route's pre-flight runs
//!   `check_observe_allowed` -> the `terminal.get` JSON-RPC over the same
//!   R12 `connect_unix_deadline` (CALL_LIMIT=10 s) first: the phase-A
//!   `POST /api/agents/<addr>/attach-ticket` must return 503 at ~10 s (in
//!   [9 s, 20 s)) carrying the exact
//!   "unix connect deadline elapsed before the socket connected" text and the
//!   "herdr-core terminal.get connect" context (the connect must not block
//!   indefinitely). A gated accept thread then drains the stale prefill queue
//!   and dispatches the existing fake handshake on every new connection (the
//!   one-shot terminal.get answer plus the Ordered hello/attach/ORD session);
//!   a phase-B ticket mints 200/43 and a real WS upgrade receives ready
//!   120x40 + ORD-1/2/3 + clean Close/EOF, proving normal recovery once
//!   accepts resume (the `terminal.attach stream` connector context is the
//!   same function on the phase-B attach hop). Phase-B accounting is pinned
//!   to exactly 4 accepted UDS connections: the ticket POST runs
//!   `open_attach` (terminal.get RPC + an eager attach stream that is
//!   dropped after mint), and the WS upgrade runs `open_attach` again
//!   (second terminal.get + the bridged attach stream) — asserted as
//!   accepted=4 / terminal_get_rpc=2 / hello_conns=2 / framed_attach=2.
//!   The connector's EAGAIN-retry /
//!   INPROGRESS-poll branches are the Author R12 in-crate teeth.
//! - t39 R11 F1/F2 scale tooth: the t32 park/fill topology expanded past the
//!   MAX_SHED_QUEUE=64 scale — 80 holder conns (16 armed T32Park workers
//!   pinned in the fake handshake + 64 CL:0 A1 POSTs queued in the
//!   16-workers/1024-queue serve-request pool), a 1024-GET fill blob whose
//!   first 960 GETs fill the residual queue and whose 961st request is
//!   offer-rejected and count>1 shed (fill conn closed by the same barrier),
//!   then 80 pipelined headers-only `Content-Length: 65536` lazy A2s all
//!   take the R12 count>1 `shed("busy-in-flight")` EOF-gated path. A
//!   `/proc/<pid>/task/*/comm` sampler caps `serve-shed-*` at SHED_REAPERS=4
//!   with a persistent worker; six concurrent observers get the exact busy
//!   503 inside 5 s; all 80 holder conns close within 10 s with zero 503
//!   bytes and no panic / reaper-spawn failure / unconfirmed-EOF >64
//!   overflow marker; a post-storm observer on the same saturated process
//!   still gets a prompt 503 (receive/refusal loop unstalled); then on a
//!   fresh R10Handoff harness four real ticket->WS sessions complete
//!   ready->marker->Close(1000)->echo->EOF plus a health ticket, proving
//!   subsequent valid admission is unstalled. The literal `queue_len()>=64`
//!   inline reap and the deleted oldest-eviction branch remain Author R12
//!   unit-covered.
//!
//! The process-wide global cap (16) is covered by the in-crate
//! `serve::attach` slot unit tests run in the named gate; loopback clients
//! all share the per-IP bucket of 4, so the global bucket is not reachable
//! black-box without 16 distinct source addresses.

#![allow(clippy::too_many_lines, clippy::too_many_arguments)]

use std::fmt::Write as FmtWrite;
use std::fs;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// --- Wire constants mirrored from the production code under test ----------

const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";
const MAIN_PROTO: &str = "spawn-terminal.v1";
const TICKET_PREFIX: &str = "spawn-attach-ticket-";

const OP_CONTINUATION: u8 = 0;
const OP_TEXT: u8 = 1;
const OP_BINARY: u8 = 2;
const OP_CLOSE: u8 = 8;
const OP_PING: u8 = 9;
const OP_PONG: u8 = 10;

const WIRE_DATA: u8 = 0;
const WIRE_CREDIT: u8 = 1;
const WIRE_CLOSE: u8 = 2;
const WIRE_RESIZE: u8 = 3;
const WIRE_HEADER_LEN: usize = 9;

const WS_MASK: [u8; 4] = [0x51, 0x46, 0x34, 0x32]; // arbitrary fixed client mask

/// R7 t28 burst size: 3 MiB of terminal output. Encoded as 192 WS binary
/// fragments of 16 KiB plus the ready frame and the terminal Close it stays
/// under the production `MAX_OUTBOUND_BYTES` (4 MiB) hard cap while far
/// exceeding the capped client receive buffer, so the plain-FIN arm
/// deterministically observes a non-flushed `WsOut` tail.
const R7_FIN_PAYLOAD_LEN: usize = 3 * 1024 * 1024;
/// Client SO_RCVBUF request for t28, matching the Author R7 unit-test
/// calibration (`set_socket_recv_buffer_size(browser, 256 KiB)`): the kernel
/// doubles the accounting, so at most ~512 KiB of unread burst sits in the
/// client kernel buffer while the gated reader waits. This size (unlike an
/// 8 KiB cap) also keeps loopback drain speed high enough that the 2 s
/// CLOSE_GRACE backstop never fires before the preserved tail drains.
const R7_FIN_RCVBUF: usize = 256 * 1024;
/// Gate delay before the t28 bare FIN: lets the fake burst reach the serve
/// session and queue in `WsOut` while the capped client socket cannot drain it.
const R7_FIN_GATE: Duration = Duration::from_millis(700);

/// R8 t31 slow-drain burst: 2 MiB of terminal output in one herdr DATA frame
/// (128 x 16 KiB WS fragments), safely under the 4 MiB `MAX_OUTBOUND_BYTES`
/// cap while taking the paced reader ~4 s to consume.
const T31_SLOW_PAYLOAD_LEN: usize = 2 * 1024 * 1024;
/// t31 client SO_RCVBUF request (64 KiB -> ~128 KiB effective after kernel
/// accounting): tight enough that the server's writes stay backpressured in
/// lockstep with the paced reads for the whole >2 s close window.
const T31_SLOW_RCVBUF: usize = 64 * 1024;
/// Paced reader chunk and inter-read pause: ~512 KiB/s nominal drain rate,
/// so the 2 MiB backlog crosses the 2 s CLOSE_GRACE with wide margin while
/// the whole test stays near the t04 32 s matrix floor.
const T31_PACE_CHUNK: usize = 4096;
const T31_PACE_DELAY: Duration = Duration::from_millis(8);
/// Minimum measured interval from the fake's terminal WIRE_CLOSE write to the
/// client's full Close frame: 2.5 s vs the fixed 2 s grace (500 ms margin).
const T31_MIN_AFTER_CLOSE: Duration = Duration::from_millis(2500);
/// Hard ceiling for the close-window drain (generous under matrix load).
const T31_MAX_AFTER_CLOSE: Duration = Duration::from_secs(15);
const T31_CLOSE_REASON: &[u8] = b"QA460-T31-R8-PROGRESS-EXTEND-OK";
const T31_HEAD_MARKER: &[u8] = b"QA460-T31-SLOW-HEAD-7q";
const T31_TAIL_MARKER: &[u8] = b"QA460-T31-SLOW-TAIL-7q";
const T31_PATTERN: u8 = 0x71;

/// R8 t32 topology constants, mirrored from the production admission math:
/// `Workers::start(MAX_IN_FLIGHT=16, MAX_REQUEST_QUEUE=1024)` sets
/// `outstanding = 1040` and `offer` fails once `active + queue.len() >= 1040`.
const T32_PARK_COUNT: usize = 16;
const T32_FILL_QUEUE: usize = 1024;
/// Number of parked conns that receive a pipelined excess A2 (more than the
/// four `serve-busy` refusers the pre-R8 ordered-writer pin could occupy).
const T32_A_EXCESS: usize = 6;
/// Per-socket deadline for observing an R8 shed (front connection severed).
const T32_SHED_TIMEOUT: Duration = Duration::from_secs(6);
/// Ceiling for conn B's prompt 503 (calibration expects tens of ms).
const T32_B_LATENCY_CEILING: Duration = Duration::from_secs(3);

/// R9 t33: terminal-Close Ping suppression + bounded grace exit. The fake
/// emits RESIZE 120x40, one small DATA marker, then settles long enough for
/// the client's deterministic Phase-A pre-close Ping/Pong parity exchange,
/// and only then writes the channel-7 WIRE_CLOSE with the t33 reason.
const T33_CLOSE_REASON: &[u8] = b"QA460-T33-R9-PING-SPAM-OK";
const T33_DATA_MARKER: &[u8] = b"QA460-T33-R9-DATA-3k";
const T33_PRE_PING_PAYLOAD: &[u8] = b"qa460-t33-pre";
/// Fake-side settle between the DATA marker and the terminal WIRE_CLOSE:
/// covers the client reading ready+DATA, sending the Phase-A Ping and
/// reading its Pong even under `--test-threads=16` matrix load (the serve
/// session poll wakes on fd readiness; 800 ms is ~3x the worst poll slice).
const T33_PRE_CLOSE_SETTLE: Duration = Duration::from_millis(800);
/// Post-Close spam cadence (mirrors the Author R9 white-box tooth's 20 ms).
const T33_SPAM_INTERVAL: Duration = Duration::from_millis(25);
/// Safety deadline for the spam writer thread (the session exits at ~2 s).
const T33_SPAM_DEADLINE: Duration = Duration::from_secs(8);
/// Main reader deadline from the Close frame to clean EOF.
const T33_EOF_DEADLINE: Duration = Duration::from_secs(12);
/// Floor for Close->EOF: the fixed 2 s `CLOSE_GRACE` backstop must actually
/// run (500 ms margin below 2000 ms for scheduler/teardown jitter).
const T33_CLOSE_TO_EOF_FLOOR: Duration = Duration::from_millis(1500);
/// Ceiling for Close->EOF: mirrors the Author R9 envelope (`< 6 s`) with
/// matrix-load margin; on R8 the Pong-flush anchor renewal pins the session
/// past this ceiling with post-Close Pongs, so the tooth fails there.
const T33_CLOSE_TO_EOF_CEILING: Duration = Duration::from_secs(6);
/// Minimum steady Ping count the spammer must have sent before EOF (~2 s at
/// 25 ms cadence yields ~80; 20 mirrors the Author's white-box assertion).
const T33_MIN_PINGS_SENT: u64 = 20;
/// Distinct client mask for the t33 spam frames (server frames stay unmasked).
const T33_SPAM_MASK: [u8; 4] = [0x51, 0x46, 0x34, 0x33];

/// R9 t34: lazy-body shed moved off the receive thread onto `ShedReaper`.
/// The pipelined A2 on a parked t32-style holder is a headers-only
/// `Content-Length: 4096` POST: `request_has_lazy_body` selects tiny_http's
/// blocking `EqualReader` path (`Some(>1024)`), and no body bytes are sent.
const T34_LAZY_LENGTH: usize = 4096;
/// Deadline for the lazy-shed holder front connection to be severed by the
/// live relay abort (the abort gate itself is bounded at 50 ms).
const T34_LAZY_SHED_TIMEOUT: Duration = Duration::from_secs(6);
/// Ceiling for unrelated fresh conns B/C receiving the exact busy 503 while
/// the lazy bundle is handed to the reaper (calibration expects single-digit
/// to low-hundreds of ms under the full overload topology).
const T34_B_LATENCY_CEILING: Duration = Duration::from_secs(3);

/// R10 t35: short-TTL viewer used to drive the wall-clock principal deadline.
/// 6 s keeps wide margin between token mint and the gate-aligned Close while
/// the whole test still finishes in ~10 s under the parallel matrix.
const T35_VIEWER_TTL: &str = "6s";
const T35_DATA_MARKER: &[u8] = b"QA460-T35-R10-DEADLINE-PRECEDENCE-9m";
const T35_CLOSE_REASON: &[u8] = b"QA460-T35-R10-CLOSE-GRACE-VS-DEADLINE";
/// The fake writes the terminal WIRE_CLOSE at wall target `D - LEAD`. With
/// the server's close anchor T0 ~= target + a few ms and `CLOSE_GRACE = 2 s`,
/// LEAD = 1700 ms puts the nominal grace end at `T0 + 2 s ~= D + 300 ms`: the
/// principal deadline D fires ~300 ms BEFORE the grace backstop while the
/// session is already in the closing state (the client receives the Close
/// frame at ~D - 1.6 s and then waits without echoing). The R10 deadline-first
/// checkpoint therefore routes to `expire_session` RST rather than the
/// grace-only clean return.
const T35_CLOSE_LEAD: Duration = Duration::from_millis(1_700);
/// Fake-side wall gate poll cadence (tight enough for ~5 ms alignment).
const T35_GATE_POLL: Duration = Duration::from_millis(5);
/// The client must observe the deadline-driven reset inside this wall window
/// after the decoded deadline D (matrix-load scheduling margin).
const T35_RESET_AFTER_DEADLINE_CEILING: Duration = Duration::from_secs(6);
/// Lower bound for the Close-frame -> reset interval: the reset cannot precede
/// D and the Close is received ~1.6 s before D by construction; 800 ms keeps a
/// wide margin against parser/scheduling jitter while proving the reset is
/// deadline-driven rather than an immediate teardown.
const T35_CLOSE_TO_RESET_FLOOR: Duration = Duration::from_millis(800);
/// Upper bound for consuming the terminal reset after the Close was parsed.
const T35_TERMINAL_WAIT: Duration = Duration::from_secs(15);
/// Wait for the exact `expire_session` marker in serve stderr.
const T35_MARKER_WAIT: Duration = Duration::from_secs(10);
/// Exact production marker (attach.rs `expire_session`).
const T35_EXPIRY_MARKER: &str = "serve-attach: session deadline expired; resetting client";

/// R10 t36: number of concurrent real ticket->WS attach handoff sessions in
/// the phase-B wave (each gets its own ticket, UDS herdr conn and socket).
const T36_HANDOFF_SESSIONS: usize = 24;
const T36_DATA_MARKER: &[u8] = b"QA460-T36-R10-HANDOFF-GUARD-5p";
const T36_CLOSE_REASON: &[u8] = b"QA460-T36-R10-HANDOFF-OK";
/// Per-session event deadline under the concurrent wave + matrix load.
const T36_SESSION_TIMEOUT: Duration = Duration::from_secs(25);
/// How long the phase-B wave waits for every session worker to finish.
const T36_WAVE_JOIN_TIMEOUT: Duration = Duration::from_mins(1);
/// Loopback per-peer observe slot bucket (`AttachBusy::Peer` cap of 4 in
/// `handle_stream`); the wave therefore runs exactly four sessions per batch.
const T36_BATCH_SIZE: usize = 4;

/// R10 t37: number of parked holder conns each hit with a lazy A2 flood.
const T37_FLOOD_CONNS: usize = 16;
/// Headers-only declared body length well above the 1024 eager-buffer cutoff
/// so tiny_http selects the blocking `EqualReader` lazy path.
const T37_LAZY_LENGTH: usize = 64 * 1024;
/// Per-conn deadline for the relay abort to sever the lazy holder front conn.
const T37_LAZY_SHED_TIMEOUT: Duration = Duration::from_secs(8);
/// Concurrent fresh observer count during the flood (B/C/D/E).
const T37_OBSERVER_COUNT: usize = 4;
const T37_OBSERVER_LATENCY_CEILING: Duration = Duration::from_secs(3);
/// `/proc/<pid>/task` sampler cadence.
const T37_SAMPLE_INTERVAL: Duration = Duration::from_millis(20);
/// After the 5 ms flood burst the sampler keeps running through this settle
/// window so it samples the POST-flood steady state: the first severed lazy
/// item spawns a persistent `serve-shed-0` worker that parks on the reaper
/// condvar until SIGTERM. Stopping the sampler in the same instant as the
/// drain joins previously let all 17 samples land before the burst.
const T37_POST_FLOOD_SETTLE: Duration = Duration::from_millis(500);
/// Production `SHED_REAPERS = 4`: the pool may spawn at most four
/// `serve-shed-N` threads (names are 12 chars, no comm truncation).
const T37_MAX_SHED_THREADS: usize = 4;
/// R15 hardened park-barrier window for t37. R14 used a bare
/// `wait_until(25 s, parked >= 16)` with a static message; rep06 of the
/// 8-rep full-binary campaign red at 15/16 inside the coordinator cleanroom
/// contention window. The deadline is aligned to the calibrated t39 45 s
/// window; the `parked >= T37_FLOOD_CONNS` threshold and every wire/count
/// ceiling below are unchanged.
const T37_PARK_BARRIER_TIMEOUT: Duration = Duration::from_secs(45);
/// Progress-log cadence for the t37/t39 park barriers.
const STORM_BARRIER_PROGRESS: Duration = Duration::from_secs(5);
/// SIGTERM -> process exit ceiling. The 16 T32Park workers are blocked in
/// `HerdrAttachStream::open` whose CALL_LIMIT is 10 s from each open start;
/// SIGTERM lands ~0.5-1 s after the parks begin, so the ordered drain joins
/// them at ~9-10 s (drain GRACE = STATEMENT_TIMEOUT = 10 s). The ceiling is
/// the production unit's `TimeoutStopSec=20 s` budget plus scheduling margin
/// for the parallel 3-round matrix; a true shutdown hang still fails loudly.
const T37_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

/// R11 t38: the production `HerdrAttachStream::open` CALL_LIMIT is 10 s;
/// the full-backlog ticket pre-flight must honor that deadline (floor with
/// scheduling margin so a fail-fast connection error cannot masquerade) and
/// return well inside the client's 25 s per-read socket timeout.
const T38_DEADLINE_FLOOR: Duration = Duration::from_secs(9);
const T38_BOUNDED_CEILING: Duration = Duration::from_secs(20);
/// How long the test waits for the recovery acceptor to drain the stale
/// prefill queue and publish `drained`.
const T38_DRAIN_WAIT: Duration = Duration::from_secs(10);
/// Recovery ticket/WS event deadline under the parallel matrix load.
const T38_RECOVERY_TIMEOUT: Duration = Duration::from_secs(20);
/// SIGTERM -> serve exit ceiling for the t38 guard (no parked workers).
const T38_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

/// R11 t39: holder conns fired past the production `MAX_SHED_QUEUE = 64`
/// scale. Exactly T32_PARK_COUNT (16) reach the armed T32Park fake because
/// the serve-request pool has 16 workers; the remaining 64 CL:0 A1 POSTs
/// occupy the Workers queue behind the parked active workers.
const T39_HOLDER_COUNT: usize = 80;
/// Headers-only declared body well above the 1024 eager cutoff (same lazy
/// `EqualReader` path as t37).
const T39_LAZY_LENGTH: usize = 64 * 1024;
/// Per-conn deadline for the R12 EOF-gated shed to close the holder conn.
const T39_LAZY_SHED_TIMEOUT: Duration = Duration::from_secs(10);
/// Concurrent fresh observers during the >64 storm (BUSY_REFUSERS=4 answers
/// them on dedicated threads; the extra two queue briefly).
const T39_OBSERVER_COUNT: usize = 6;
const T39_OBSERVER_LATENCY_CEILING: Duration = Duration::from_secs(5);
/// `/proc/<pid>/task` sampler cadence (same as t37).
const T39_SAMPLE_INTERVAL: Duration = Duration::from_millis(20);
/// Post-burst settle so the sampler observes the persistent reaper worker.
const T39_POST_FLOOD_SETTLE: Duration = Duration::from_millis(600);
/// Production `SHED_REAPERS = 4` cap.
const T39_MAX_SHED_THREADS: usize = 4;
/// Hardened park-barrier window for a cold parallel matrix burst.
const T39_PARK_BARRIER_TIMEOUT: Duration = Duration::from_secs(45);
/// Phase-B post-storm real handoff sessions on a fresh harness (one batch,
/// matching the loopback per-peer observe slot bucket of 4).
const T39_POST_SESSION_COUNT: usize = 4;
/// Post-storm same-process observer 503 ceiling.
const T39_POST_OBSERVER_CEILING: Duration = Duration::from_secs(5);
/// Phase-B wave join ceiling.
const T39_POST_WAVE_TIMEOUT: Duration = Duration::from_mins(1);

/// R15 t41 phase 2 (Codex R14 sole P2): the fatal unmasked 7 B prefix
/// (`81 05 hello`) that arms Close(1002) on parse abort.
const T41_SPLIT_FATAL_PREFIX: &[u8] = &[0x81_u8, 0x05, b'h', b'e', b'l', b'l', b'o'];
/// Residual tail written as a SECOND write after the fatal prefix. It is
/// deliberately far above the 16 KiB WS read budget (`> 16 KiB` contract)
/// so a substantial unread tail remains in the kernel/relay receive queues
/// when the fatal abort stops reading. On the R15 product (`ad422c75`) the
/// post-Close `tcp_close()` can emit RST before the preserved Close(1002)
/// reaches the peer (calibration RED); Author R16 adds flush +
/// `shutdown(Write)` + bounded drain so the client observes strict Ok(0).
const T41_SPLIT_TAIL_LEN: usize = 48 * 1024;
/// Strict orderly-EOF deadline for the split-tail phase. The calibrated
/// GREEN path returns in milliseconds; 5 s matches phase 1.
const T41_SPLIT_EOF_TIMEOUT: Duration = Duration::from_secs(5);
/// Close-frame deadline for the split-tail phase.
const T41_SPLIT_CLOSE_TIMEOUT: Duration = Duration::from_secs(10);

const EVID_ROOT: &str = "/data01/t3-evidence/qa460-r3-seed-qa/per-test";
const RUN_ROOT: &str = "/data01/tmp/qa460-r3-run/cli";

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
static CONN_COUNTER: AtomicU64 = AtomicU64::new(0);
static WEB_COUNTER: AtomicU64 = AtomicU64::new(0);
/// R10 t35: wall-clock target (epoch milliseconds) at which the
/// `R10DeadlineClose` fake arm writes its terminal WIRE_CLOSE. `0` means
/// "unset" (the arm falls back to a short settle). Only the single t35 test
/// drives that script kind, so a process-global atomic is parallel-safe.
static T35_CLOSE_TARGET_WALL_MS: AtomicU64 = AtomicU64::new(0);

/// Current wall clock as epoch milliseconds (same CLOCK_REALTIME source the
/// production `Clocks::now().wall_ms` and the `sv1` token `exp` use).
fn wall_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(u64::MAX, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Decode the whole-second expiry `exp` (epoch seconds) from an
/// `sv1.<exp>.<b64url-hmac>` viewer token and return it as epoch millis — the
/// exact `StreamDeadline::WallClock { expires_at_ms }` the serve derives from
/// the same principal.
fn viewer_token_expiry_ms(token: &str) -> i64 {
    let mut parts = token.split('.');
    let prefix = parts.next().unwrap_or("");
    let exp = parts.next().unwrap_or("");
    assert_eq!(
        prefix, "sv1",
        "t35: unexpected viewer token prefix: {prefix:?}"
    );
    let exp_secs: i64 = exp
        .parse()
        .unwrap_or_else(|error| panic!("t35: viewer token exp {exp:?} not epoch secs: {error}"));
    exp_secs
        .checked_mul(1_000)
        .expect("t35: viewer exp millis fits i64")
}

// --- Filesystem / timing helpers -------------------------------------------

fn run_root() -> PathBuf {
    let root = PathBuf::from(RUN_ROOT);
    let _ = fs::create_dir_all(&root);
    root
}

fn unique_dir(tag: &str) -> PathBuf {
    let n = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = run_root().join(format!("{tag}-{}-{n}", std::process::id()));
    for sub in ["xdg", "home", "tmp", "web"] {
        fs::create_dir_all(dir.join(sub)).expect("create harness subdir");
    }
    dir
}

fn evidence_dir(tag: &str) -> PathBuf {
    let dir = PathBuf::from(EVID_ROOT).join(tag);
    fs::create_dir_all(&dir).expect("create evidence dir");
    dir
}

fn next_web_name(prefix: &str) -> String {
    let n = WEB_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("qa460-r3-{prefix}-{n}.txt")
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(out, "{b:02x}").expect("hex formatting into String");
    }
    out
}

/// Extract the value of a flat JSON string field (`"key":"value"`).
fn extract_json_string(haystack: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = haystack.find(&needle)? + needle.len();
    let rest = &haystack[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Minimal JSON string unescaper for the flat ticket error answers. Decodes
/// the common single-char escapes and `\uXXXX` (the QA payloads need no
/// surrogate pairs). Used by t18 to inspect the *decoded* upstream refusal
/// message independently of the HTTP JSON encoder's escaping layer.
fn json_unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('b') => out.push('\u{0008}'),
            Some('f') => out.push('\u{000c}'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('u') => {
                let mut code = 0_u32;
                for _ in 0..4 {
                    let Some(hex) = chars.next() else { break };
                    code = code * 16 + hex.to_digit(16).unwrap_or(0);
                }
                if let Some(decoded) = char::from_u32(code) {
                    out.push(decoded);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn wait_until<F>(timeout: Duration, mut predicate: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return predicate();
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Return the last `max_chars` Unicode scalar values of `text` on a char
/// boundary (log tails must not panic on a multi-byte UTF-8 cut).
fn tail_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(total - max_chars).collect()
}

/// Lossy UTF-8 preview of raw wire bytes capped at `max_bytes`, with an
/// explicit truncation marker carrying the original length. Used in barrier
/// failure panics so a stray 503/RST bundle is self-capturing in the test
/// output instead of being lost when the tag-fixed per-test evidence dir is
/// overwritten by a later same-tag run.
fn lossy_preview(bytes: &[u8], max_bytes: usize) -> String {
    use std::fmt::Write as _;
    let (slice, truncated) = if bytes.len() > max_bytes {
        (&bytes[..max_bytes], true)
    } else {
        (bytes, false)
    };
    let mut preview = String::from_utf8_lossy(slice).into_owned();
    if truncated {
        let _ = write!(
            preview,
            "…[truncated {} of {} bytes]",
            bytes.len() - max_bytes,
            bytes.len()
        );
    }
    preview
}

/// One-line self-capturing barrier diagnostic: armed-park count + roster
/// (`conn=<uds-conn>:<terminal>`), fake hello/frame/rpc counters and the
/// serve process's `/proc/<pid>/task/*/comm` snapshot.
fn storm_barrier_diag(serve_pid: u32, fake: &FakeHerdr) -> String {
    format!(
        "parked_count={} parked_terminals=[{}] hellos={} framed={} rpc={} serve_comms={:?}",
        fake.parked_count(),
        fake.parked_terminals_snapshot().join(", "),
        fake.hello_count(),
        fake.framed_count(),
        fake.rpc_count(),
        proc_thread_comms(serve_pid),
    )
}

/// Snapshot of serve-side TCP sockets bound to `port` from the network
/// namespace's `/proc/net/tcp[6]`: returns
/// `(established_socket_count, sum_of_unread_kernel_rx_bytes)`. The serve
/// listener owns `port` exclusively; client sockets show their ephemeral
/// local port and are therefore excluded. State `01` = ESTABLISHED; the
/// `tx:rx` queue field's rx half is bytes received by the kernel but not yet
/// read by the serve process.
fn serve_tcp_socket_stats(port: u16) -> (usize, usize) {
    let port_hex = format!("{port:04X}");
    let mut established = 0_usize;
    let mut rx_unread = 0_usize;
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 5 {
                continue;
            }
            let local = fields[1];
            let state = fields[3];
            let queue = fields[4];
            let Some(local_port) = local.rsplit(':').next() else {
                continue;
            };
            if local_port != port_hex || state != "01" {
                continue;
            }
            established += 1;
            // Sum across EVERY serve socket: the fence requires the aggregate
            // kernel RX backlog to be zero, not merely the last /proc row's
            // queue.
            if let Some(rx_hex) = queue.split(':').nth(1)
                && let Ok(rx) = u32::from_str_radix(rx_hex, 16)
            {
                rx_unread = rx_unread.saturating_add(rx as usize);
            }
        }
    }
    (established, rx_unread)
}

/// R15 t39 wave-2 admission fence: wait until at least `expected_conns`
/// serve-side connections are established AND every serve socket's kernel
/// receive queue has drained (the tiny_http parser threads have read the
/// request heads). This is the strongest std-only rendezvous available —
/// there is no black-box Workers-queue-depth signal (see the R14 QA report
/// topology note) — and callers retain the calibrated parse->offer settle.
fn wait_serve_rx_drained(port: u16, expected_conns: usize, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let (established, rx_unread) = serve_tcp_socket_stats(port);
        if established >= expected_conns && rx_unread == 0 {
            return true;
        }
        if Instant::now() >= deadline {
            eprintln!(
                "qa460-r15 fence: rx-drain wait timeout port={port} expected_conns={expected_conns} \
                 established={established} rx_unread={rx_unread}"
            );
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Count of ESTABLISHED serve-side sockets on `port` (failure diagnostics).
fn serve_established_count(port: u16) -> usize {
    serve_tcp_socket_stats(port).0
}

/// Open one t37/t39 storm holder connection and write its CL:0
/// attach-ticket A1. The 200 ms read timeout is armed so the later drain
/// threads own the socket; the returned stream is pushed into the test's
/// `parks` Vec in holder-index order (`parks[i]` == terminal `{tag}{i}`).
fn storm_holder_a1(
    port: u16,
    host: &str,
    origin: &str,
    viewer: &str,
    tag: &str,
    i: usize,
) -> TcpStream {
    let address = format!("{tag}{i}");
    let mut stream =
        tcp_connect(port).unwrap_or_else(|error| panic!("{tag} holder {i} connect: {error}"));
    let holder = format!(
        "POST /api/agents/{address}/attach-ticket HTTP/1.1\r\n\
         Host: {host}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {viewer}\r\n\
         Content-Length: 0\r\n\
         \r\n"
    );
    stream
        .write_all(holder.as_bytes())
        .unwrap_or_else(|error| panic!("{tag} holder {i} POST write: {error}"));
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap_or_else(|error| panic!("{tag} holder {i} set read timeout: {error}"));
    stream
}

// --- Minimal HTTP/1.1 client ------------------------------------------------

struct HttpHead {
    status: u16,
    headers: Vec<(String, String)>,
    /// Raw head bytes (status line + headers + terminating blank line).
    raw: Vec<u8>,
}

impl HttpHead {
    fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &name)
            .map(|(_, v)| v.as_str())
    }

    fn raw_lower(&self) -> String {
        String::from_utf8_lossy(&self.raw).to_ascii_lowercase()
    }
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    /// Exact wire head bytes (status line + headers + blank line), retained
    /// so raw-header contracts (e.g. a literal `Connection: close`) can be
    /// diagnosed from the bytes actually on the socket.
    raw: Vec<u8>,
}

impl HttpReply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn raw_head_text(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &name)
            .map(|(_, v)| v.as_str())
    }
}

fn tcp_connect(port: u16) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(25)))?;
    stream.set_write_timeout(Some(Duration::from_secs(25)))?;
    Ok(stream)
}

/// Cap the client TCP receive buffer (R7 t28 deterministic backpressure
/// gate) via the safe `rustix` sockopt wrapper (the workspace forbids
/// `unsafe_code`). The kernel rounds/accounts the request upward with a
/// doubling, but a 256 KiB request keeps received-but-unread data near
/// ~512 KiB, far below the ~3 MiB burst, so a large `WsOut` tail is still
/// unsent when the plain FIN arm runs. Mirrors the Author R7 in-process
/// calibration in `serve::attach::tests::r7_..._plain_fin_...`.
fn cap_tcp_recv_buffer(stream: &TcpStream, bytes: usize) -> io::Result<()> {
    Ok(rustix::net::sockopt::set_socket_recv_buffer_size(
        stream, bytes,
    )?)
}

fn read_http_head<R: BufRead>(reader: &mut R) -> io::Result<HttpHead> {
    let mut raw = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "EOF before HTTP head terminator",
            ));
        }
        raw.extend_from_slice(&line);
        if raw.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let _version = parts.next();
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok(HttpHead {
        status,
        headers,
        raw,
    })
}

fn read_body<R: Read>(reader: &mut R, head: &HttpHead) -> Vec<u8> {
    let len = head
        .header("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; len];
    if len > 0 {
        reader
            .read_exact(&mut body)
            .expect("read declared response body");
    }
    body
}

/// Serialize a raw HTTP/1.x request from an explicit ordered header list.
fn http_request_bytes(
    method: &str,
    target: &str,
    version: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Vec<u8> {
    let mut out = format!("{method} {target} HTTP/{version}\r\n").into_bytes();
    for (key, value) in headers {
        out.extend_from_slice(format!("{key}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

/// A raw HTTP request with full control over headers, declared length and
/// body (needed for the auth-before-body and duplicate-header probes).
struct RawReq {
    method: String,
    path: String,
    version: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    declared_len: Option<usize>,
}

impl RawReq {
    fn post(path: &str) -> Self {
        Self {
            method: "POST".to_string(),
            path: path.to_string(),
            version: "1.1".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
            declared_len: None,
        }
    }

    fn header(mut self, key: &str, value: &str) -> Self {
        self.headers.push((key.to_string(), value.to_string()));
        self
    }

    fn bearer(self, token: &str) -> Self {
        self.header("Authorization", &format!("Bearer {token}"))
    }

    fn body(mut self, body: Vec<u8>) -> Self {
        self.body = body;
        self
    }

    fn declare_length(mut self, len: usize) -> Self {
        self.declared_len = Some(len);
        self
    }

    fn bytes(&self) -> Vec<u8> {
        let mut out =
            format!("{} {} HTTP/{}\r\n", self.method, self.path, self.version).into_bytes();
        for (key, value) in &self.headers {
            out.extend_from_slice(format!("{key}: {value}\r\n").as_bytes());
        }
        let length = self.declared_len.unwrap_or(self.body.len());
        out.extend_from_slice(format!("Content-Length: {length}\r\n").as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }

    fn send(&self, port: u16) -> io::Result<HttpReply> {
        let mut stream = tcp_connect(port)?;
        stream.write_all(&self.bytes())?;
        let mut reader = BufReader::new(stream);
        let head = read_http_head(&mut reader)?;
        let body = read_body(&mut reader, &head);
        Ok(HttpReply {
            status: head.status,
            headers: head.headers,
            body,
            raw: head.raw,
        })
    }
}

/// One persistent connection with a preserving `BufReader` (used for
/// keep-alive and pipelining tests).
struct Conn {
    reader: BufReader<TcpStream>,
}

impl Conn {
    fn connect(port: u16) -> io::Result<Self> {
        Ok(Self {
            reader: BufReader::new(tcp_connect(port)?),
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let stream = self.reader.get_mut();
        stream.write_all(bytes)?;
        stream.flush()?;
        Ok(())
    }

    /// Half-close the client write side (send FIN) without dropping the
    /// read side: the server observes EOF on its request stream while this
    /// client can still read the terminal response.
    fn shutdown_write(&mut self) -> io::Result<()> {
        self.reader.get_ref().shutdown(Shutdown::Write)
    }

    fn read_head(&mut self) -> io::Result<HttpHead> {
        read_http_head(&mut self.reader)
    }

    fn read_reply(&mut self) -> io::Result<HttpReply> {
        let head = read_http_head(&mut self.reader)?;
        let body = read_body(&mut self.reader, &head);
        Ok(HttpReply {
            status: head.status,
            headers: head.headers,
            body,
            raw: head.raw,
        })
    }

    fn into_ws(self, head: HttpHead) -> WsReader {
        WsReader::from_buf(self.reader, head)
    }

    /// Wait up to `timeout` for the peer to close/reset the connection after
    /// the last consumed reply. Any bytes the server sent after that reply
    /// (e.g. a smuggled response) are returned in the variant payload.
    fn wait_close(&mut self, timeout: Duration) -> CloseWait {
        let deadline = Instant::now() + timeout;
        let _ = self
            .reader
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(250)));
        let mut extra = Vec::new();
        loop {
            let mut buf = [0_u8; 4096];
            match self.reader.read(&mut buf) {
                Ok(0) => return CloseWait::Eof(extra),
                Ok(n) => extra.extend_from_slice(&buf[..n]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    if Instant::now() >= deadline {
                        return CloseWait::Open(extra);
                    }
                }
                Err(error) => return CloseWait::Reset(error.to_string(), extra),
            }
        }
    }
}

/// Terminal observation of a keep-alive connection after a reply.
enum CloseWait {
    /// FIN/EOF observed; bytes after the consumed reply are attached.
    Eof(Vec<u8>),
    /// RST or another read error; the error text and trailing bytes attached.
    Reset(String, Vec<u8>),
    /// Still open at the deadline; any trailing bytes attached.
    Open(Vec<u8>),
}

impl CloseWait {
    fn is_terminal(&self) -> bool {
        matches!(self, CloseWait::Eof(_) | CloseWait::Reset(..))
    }

    fn trailing_bytes(&self) -> &[u8] {
        match self {
            CloseWait::Eof(bytes) | CloseWait::Open(bytes) | CloseWait::Reset(_, bytes) => bytes,
        }
    }

    fn describe(&self) -> String {
        match self {
            CloseWait::Eof(bytes) => format!("EOF ({} trailing bytes)", bytes.len()),
            CloseWait::Reset(error, bytes) => {
                format!("RESET {error} ({} trailing bytes)", bytes.len())
            }
            CloseWait::Open(bytes) => format!("STILL OPEN ({} trailing bytes)", bytes.len()),
        }
    }
}

/// Raw client socket for stall/release probes: deadline-bounded reads with a
/// byte accumulator so a partial HTTP head or an immediate teardown can be
/// observed without a blocking read.
struct StallSocket {
    stream: TcpStream,
    bytes: Vec<u8>,
}

// The payload bytes/error text are retained purely for the `Debug`
// diagnostic printed when a release expectation fails; dead-code analysis
// ignores fields read only by a derived `Debug` impl.
#[allow(dead_code)]
#[derive(Debug)]
enum StallObservation {
    /// A complete response head arrived: status code and raw head bytes.
    Reply(u16, Vec<u8>),
    /// Peer closed before any complete head.
    Closed(Vec<u8>),
    /// Read error (typically RST).
    Reset(String, Vec<u8>),
    /// Deadline elapsed with no complete head and no teardown.
    Stalled(Vec<u8>),
}

fn find_header_end(haystack: &[u8]) -> Option<usize> {
    haystack.windows(4).position(|window| window == b"\r\n\r\n")
}

impl StallSocket {
    fn connect(port: u16) -> io::Result<Self> {
        let stream = tcp_connect(port)?;
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        Ok(Self {
            stream,
            bytes: Vec::new(),
        })
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)?;
        self.stream.flush()?;
        Ok(())
    }

    /// Poll until a complete head, EOF/reset, or `timeout` elapses.
    fn observe(&mut self, timeout: Duration) -> StallObservation {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(end) = find_header_end(&self.bytes) {
                let head = String::from_utf8_lossy(&self.bytes[..end + 4]);
                let status = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .and_then(|code| code.parse::<u16>().ok())
                    .unwrap_or(0);
                return StallObservation::Reply(status, self.bytes[..end + 4].to_vec());
            }
            if Instant::now() >= deadline {
                return StallObservation::Stalled(self.bytes.clone());
            }
            let mut tmp = [0_u8; 4096];
            match self.stream.read(&mut tmp) {
                Ok(0) => return StallObservation::Closed(self.bytes.clone()),
                Ok(n) => self.bytes.extend_from_slice(&tmp[..n]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    // Keep polling until the deadline.
                }
                Err(error) => {
                    return StallObservation::Reset(error.to_string(), self.bytes.clone());
                }
            }
        }
    }
}

/// Exchange one complete raw request blob on a fresh connection.
fn raw_http_exchange(port: u16, bytes: &[u8]) -> HttpReply {
    let mut stream = tcp_connect(port).expect("connect raw exchange");
    stream.write_all(bytes).expect("write raw exchange");
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader).expect("read raw head");
    let body = read_body(&mut reader, &head);
    HttpReply {
        status: head.status,
        headers: head.headers,
        body,
        raw: head.raw,
    }
}

/// Send one raw blob on a fresh connection and collect EVERY byte the peer
/// emits until clean EOF, a reset/error, or `timeout` elapses. Unlike
/// [`raw_http_exchange`] this does not parse a response: it pins exact
/// raw-refusal wire literals and proves no extra/duplicate bytes follow.
/// Returns `(collected_bytes, saw_clean_eof)`.
fn raw_exchange_collect(port: u16, bytes: &[u8], timeout: Duration) -> (Vec<u8>, bool) {
    let mut stream = tcp_connect(port).expect("connect raw collect");
    stream.write_all(bytes).expect("write raw collect");
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let deadline = Instant::now() + timeout;
    let mut collected = Vec::new();
    let mut buf = [0_u8; 4096];
    let mut clean_eof = false;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => {
                clean_eof = true;
                break;
            }
            Ok(read) => collected.extend_from_slice(&buf[..read]),
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (collected, clean_eof)
}

/// Count occurrences of the HTTP/1.x status-line prefix in a raw wire blob
/// (used to prove a malformed pipeline never produces a second response).
fn count_status_lines(wire: &[u8]) -> usize {
    wire.windows(b"HTTP/1.1 ".len())
        .filter(|window| *window == b"HTTP/1.1 ")
        .count()
}

fn try_http_get(port: u16, path: &str) -> io::Result<HttpReply> {
    let bytes = http_request_bytes(
        "GET",
        path,
        "1.1",
        &[
            ("Host".to_string(), format!("127.0.0.1:{port}")),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    let mut stream = tcp_connect(port)?;
    stream.write_all(&bytes)?;
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader)?;
    let body = read_body(&mut reader, &head);
    Ok(HttpReply {
        status: head.status,
        headers: head.headers,
        body,
        raw: head.raw,
    })
}

fn wait_http_get(port: u16, path: &str, expect: &[u8], timeout: Duration) -> bool {
    wait_until(timeout, || {
        try_http_get(port, path).is_ok_and(|reply| reply.status == 200 && reply.body == expect)
    })
}

/// Build a standard ticket-bearing WebSocket upgrade request.
fn upgrade_request_bytes(
    port: u16,
    address: &str,
    ticket: Option<&str>,
    key: &str,
    origin: &str,
    protocol_value: Option<&str>,
    version: &str,
    extra_headers: &[(&str, &str)],
) -> Vec<u8> {
    let protocol = match protocol_value {
        Some(value) => value.to_string(),
        None => match ticket {
            Some(ticket) => format!("{MAIN_PROTO}, {TICKET_PREFIX}{ticket}"),
            None => MAIN_PROTO.to_string(),
        },
    };
    let mut out = format!(
        "GET /api/agents/{address}/attach HTTP/{version}\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Origin: {origin}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Protocol: {protocol}\r\n",
    )
    .into_bytes();
    for (key, value) in extra_headers {
        out.extend_from_slice(format!("{key}: {value}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn send_upgrade_expect_error(
    port: u16,
    address: &str,
    ticket: Option<&str>,
    origin: &str,
    protocol_value: Option<&str>,
    version: &str,
) -> HttpReply {
    raw_http_exchange(
        port,
        &upgrade_request_bytes(
            port,
            address,
            ticket,
            RFC_KEY,
            origin,
            protocol_value,
            version,
            &[],
        ),
    )
}

/// Build a `Transfer-Encoding: chunked` ticket POST with one chunk.
fn chunked_ticket_request(
    port: u16,
    path: &str,
    origin: &str,
    token: &str,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {token}\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\
         \r\n"
    )
    .into_bytes();
    let size = u32::try_from(payload.len()).expect("chunk payload fits u32");
    out.extend_from_slice(format!("{size:x}\r\n").as_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\r\n0\r\n\r\n");
    out
}

/// Build a keep-alive `Transfer-Encoding: chunked` ticket POST split into
/// explicit chunks, with NO `Connection: close` header. Under the R5 TE
/// contract the route answers terminal 411 and forces the close; used by
/// t02 case 3b and the t16 pipeline-smuggle blob.
fn chunked_ticket_keepalive(
    port: u16,
    path: &str,
    origin: &str,
    token: &str,
    chunks: &[&[u8]],
) -> Vec<u8> {
    let mut out = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {token}\r\n\
         Transfer-Encoding: chunked\r\n\
         \r\n"
    )
    .into_bytes();
    for chunk in chunks {
        let size = u32::try_from(chunk.len()).expect("chunk payload fits u32");
        out.extend_from_slice(format!("{size:x}\r\n").as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

/// Build a keep-alive declared-length ticket POST with no `Connection` header
/// and an explicit body (t15 declared-body reuse matrix).
fn declared_ticket_keepalive(
    port: u16,
    path: &str,
    origin: &str,
    token: &str,
    body: &[u8],
) -> Vec<u8> {
    http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), format!("127.0.0.1:{port}")),
            ("Origin".to_string(), origin.to_string()),
            ("Authorization".to_string(), format!("Bearer {token}")),
        ],
        body,
    )
}

// --- WebSocket client codec (RFC 6455, client-masked frames) ----------------

#[derive(Debug)]
enum WsEvent {
    Message(u8, Vec<u8>),
    /// The observe protocol never sends server-initiated pings; the codec
    /// retains the event for RFC completeness.
    #[allow(dead_code)]
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(u16, Vec<u8>),
}

/// Stream capability the WS codec needs for deadline-bounded reads.
/// `TcpStream` implements it directly; the t31 pacing adapter delegates to its
/// inner socket so the same reassembly and assertion helpers drive a slow
/// active reader without duplicating the RFC 6455 codec.
trait SocketTimeout {
    fn set_socket_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl SocketTimeout for TcpStream {
    fn set_socket_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)
    }
}

struct WsReader<S = TcpStream> {
    reader: BufReader<S>,
    head: HttpHead,
    frag: Vec<u8>,
    frag_opcode: Option<u8>,
}

struct RawFrame {
    opcode: u8,
    fin: bool,
    payload: Vec<u8>,
}

fn read_raw_frame<R: Read>(reader: &mut R) -> io::Result<RawFrame> {
    let mut header = [0_u8; 2];
    reader.read_exact(&mut header)?;
    let first = header[0];
    let second = header[1];
    let fin = first & 0x80 != 0;
    let opcode = first & 0x0F;
    let masked = second & 0x80 != 0;
    let length_bits = second & 0x7F;
    let length = match length_bits {
        126 => {
            let mut extended = [0_u8; 2];
            reader.read_exact(&mut extended)?;
            usize::from(u16::from_be_bytes(extended))
        }
        127 => {
            let mut extended = [0_u8; 8];
            reader.read_exact(&mut extended)?;
            usize::try_from(u64::from_be_bytes(extended))
                .map_err(|_| io::Error::new(ErrorKind::InvalidData, "frame length overflow"))?
        }
        _ => usize::from(length_bits),
    };
    let mask = if masked {
        let mut mask = [0_u8; 4];
        reader.read_exact(&mut mask)?;
        Some(mask)
    } else {
        None
    };
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload)?;
    if let Some(mask) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Ok(RawFrame {
        opcode,
        fin,
        payload,
    })
}

fn mask_frame(opcode: u8, fin: bool, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(2 + 4 + payload.len());
    frame.push(if fin { 0x80 } else { 0 } | opcode);
    if payload.len() <= 125 {
        frame.push(0x80 | u8::try_from(payload.len()).expect("frame len <= 125"));
    } else if payload.len() <= 65_535 {
        frame.push(0x80 | 0x7e);
        let length = u16::try_from(payload.len()).expect("frame len <= u16");
        frame.extend_from_slice(&length.to_be_bytes());
    } else {
        frame.push(0x80 | 0x7f);
        let length = u64::try_from(payload.len()).expect("frame len fits u64");
        frame.extend_from_slice(&length.to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    for (index, byte) in payload.iter().enumerate() {
        frame.push(byte ^ mask[index % 4]);
    }
    frame
}

impl<S: Read + Write + SocketTimeout> WsReader<S> {
    /// Construct from a head parse that may already have buffered WS bytes
    /// inside the `BufReader` (pipelined frames): the buffer is preserved.
    fn from_buf(reader: BufReader<S>, head: HttpHead) -> Self {
        Self {
            reader,
            head,
            frag: Vec::new(),
            frag_opcode: None,
        }
    }

    fn accept(&self) -> Option<&str> {
        self.head.header("sec-websocket-accept")
    }

    fn protocol(&self) -> Option<&str> {
        self.head.header("sec-websocket-protocol")
    }

    fn raw_head_lower(&self) -> String {
        self.head.raw_lower()
    }

    fn set_read_timeout(&mut self, timeout: Duration) {
        let _ = self.reader.get_ref().set_socket_read_timeout(Some(timeout));
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let frame = mask_frame(opcode, true, payload, WS_MASK);
        self.reader.get_mut().write_all(&frame)?;
        self.reader.get_mut().flush()?;
        Ok(())
    }

    fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send_frame(OP_TEXT, text.as_bytes())
    }

    fn send_binary(&mut self, payload: &[u8]) -> io::Result<()> {
        self.send_frame(OP_BINARY, payload)
    }

    fn send_close(&mut self, code: u16) -> io::Result<()> {
        self.send_frame(OP_CLOSE, &code.to_be_bytes())
    }

    fn send_raw_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.reader.get_mut().write_all(bytes)?;
        self.reader.get_mut().flush()?;
        Ok(())
    }

    /// Read until the server closes the connection (EOF) or `timeout`
    /// elapses. Any bytes arriving after the last consumed WS frame are
    /// returned (an empty vec on clean EOF is the expected Close-then-FIN
    /// shape). A timeout is an error so a stranded session fails the test.
    fn read_eof(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        self.set_read_timeout(Duration::from_millis(250));
        let deadline = Instant::now() + timeout;
        let mut trailing = Vec::new();
        let mut buf = [0_u8; 4096];
        loop {
            match self.reader.read(&mut buf) {
                Ok(0) => return Ok(trailing),
                Ok(read) => trailing.extend_from_slice(&buf[..read]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            format!(
                                "WS did not reach EOF within {timeout:?}; {} trailing byte(s)",
                                trailing.len()
                            ),
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn next_event(&mut self) -> io::Result<Option<WsEvent>> {
        loop {
            let frame = read_raw_frame(&mut self.reader)?;
            match frame.opcode {
                OP_CONTINUATION => {
                    self.frag.extend_from_slice(&frame.payload);
                    if frame.fin {
                        let opcode = self.frag_opcode.take().unwrap_or(OP_BINARY);
                        let payload = std::mem::take(&mut self.frag);
                        return Ok(Some(WsEvent::Message(opcode, payload)));
                    }
                }
                OP_TEXT | OP_BINARY => {
                    if frame.fin {
                        return Ok(Some(WsEvent::Message(frame.opcode, frame.payload)));
                    }
                    self.frag_opcode = Some(frame.opcode);
                    self.frag = frame.payload;
                }
                OP_PING => return Ok(Some(WsEvent::Ping(frame.payload))),
                OP_PONG => return Ok(Some(WsEvent::Pong(frame.payload))),
                OP_CLOSE => {
                    let code = if frame.payload.len() >= 2 {
                        u16::from_be_bytes([frame.payload[0], frame.payload[1]])
                    } else {
                        0
                    };
                    return Ok(Some(WsEvent::Close(code, frame.payload[2..].to_vec())));
                }
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("unexpected server WS opcode {}", frame.opcode),
                    ));
                }
            }
        }
    }
}

impl WsReader<TcpStream> {
    /// Half-close the client write side (TCP FIN) while keeping the read
    /// side open for the server's Close frame / EOF (R6 P2-3 tooth).
    fn shutdown_write(&mut self) -> io::Result<()> {
        self.reader.get_ref().shutdown(Shutdown::Write)
    }
}

/// Read the next event with a strict deadline; panic with context otherwise.
fn expect_event<S: Read + Write + SocketTimeout>(
    ws: &mut WsReader<S>,
    timeout: Duration,
    what: &str,
) -> WsEvent {
    ws.set_read_timeout(timeout);
    match ws.next_event() {
        Ok(Some(event)) => event,
        Ok(None) => panic!("{what}: WS stream ended before the expected event"),
        Err(error) => panic!("{what}: reading WS event: {error}"),
    }
}

fn expect_binary<S: Read + Write + SocketTimeout>(
    ws: &mut WsReader<S>,
    timeout: Duration,
    what: &str,
) -> Vec<u8> {
    match expect_event(ws, timeout, what) {
        WsEvent::Message(OP_BINARY, payload) => payload,
        other => panic!("{what}: expected a binary frame, got {other:?}"),
    }
}

/// The next event must be a Close; return `(code, reason)`.
fn expect_close<S: Read + Write + SocketTimeout>(
    ws: &mut WsReader<S>,
    timeout: Duration,
) -> (u16, String) {
    ws.set_read_timeout(timeout);
    match ws.next_event() {
        Ok(Some(WsEvent::Close(code, reason))) => {
            (code, String::from_utf8_lossy(&reason).into_owned())
        }
        Ok(Some(other)) => panic!("expected Close frame, got {other:?}"),
        Ok(None) => panic!("WS stream ended before Close"),
        Err(error) => panic!("waiting for Close: {error}"),
    }
}

/// Perform a standard ticket upgrade on a fresh connection.
fn open_ws(port: u16, address: &str, ticket: Option<&str>, origin: &str) -> io::Result<WsReader> {
    open_ws_bytes(
        port,
        &upgrade_request_bytes(port, address, ticket, RFC_KEY, origin, None, "1.1", &[]),
    )
}

/// Upgrade from an arbitrary raw request blob (custom headers / pipeline).
fn open_ws_bytes(port: u16, bytes: &[u8]) -> io::Result<WsReader> {
    let mut stream = tcp_connect(port)?;
    stream.write_all(bytes)?;
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader)?;
    if head.status != 101 {
        let body = read_body(&mut reader, &head);
        return Err(io::Error::other(format!(
            "upgrade expected 101, got {}: {}",
            head.status,
            String::from_utf8_lossy(&body)
        )));
    }
    Ok(WsReader::from_buf(reader, head))
}

/// Upgrade after capacity release; a 503 (slot not yet returned) is retried
/// because the ticket is only redeemed after a slot is reserved.
fn open_ws_retry(port: u16, address: &str, ticket: &str, origin: &str, attempts: u32) -> WsReader {
    let mut last = String::new();
    for _ in 0..attempts {
        match open_ws(port, address, Some(ticket), origin) {
            Ok(ws) => return ws,
            Err(error) => {
                last = error.to_string();
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
    panic!("upgrade did not succeed after {attempts} attempts: {last}");
}

// --- Fake herdr-core over UDS ----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScriptKind {
    /// Hello + attach reply only, then record every server frame.
    Idle,
    /// RESIZE 120x40 then three ordered DATA frames.
    Ordered,
    /// RESIZE 100x30 then two DATA frames for ack/credit accounting.
    AckSeq,
    /// RESIZE + one DATA frame, then stay open until the server closes.
    Sigterm,
    /// Valid attach reply, then a 5-byte partial frame header and EOF.
    Truncate,
    /// One-shot `terminal.get` JSON-RPC refusal carrying a credential, JSON
    /// escaped control bytes and a long padding run (t18 redaction/bounding).
    TerminalGetRefusal,
    /// RESIZE 120x40 then one queued DATA frame, then keep the UDS conn
    /// open while a recorder drains server frames until the session ends
    /// (t25 client half-close / Close-before-EOF).
    HalfClose,
    /// R7 t27 Case A: RESIZE 120x40, two ordered terminal DATA frames, then
    /// a channel-7 WIRE_CLOSE carrying `terminal connection closed`; the
    /// recorder drains server->herdr frames until the session ends.
    R7HerdrCloseReason,
    /// R7 t27 Case B: RESIZE 120x40 + one terminal DATA frame, then a clean
    /// UDS EOF (drop reader clone and stream) so the herdr-eof Preserve arm
    /// owns the terminal Close reason.
    R7HerdrEof,
    /// R7 t28: RESIZE 120x40 + one ~3 MiB channel-7 DATA frame (a single
    /// herdr wire frame; the relay fragments it into 192 WS frames), then
    /// keep draining while the gated client races a bare FIN.
    R7FinLarge,
    /// R8 t31: RESIZE 120x40, HEAD marker DATA, one ~2 MiB patterned DATA
    /// frame, TAIL marker DATA, then a channel-7 WIRE_CLOSE with the t31
    /// reason; a shared mark records the close-write instant so the test can
    /// measure the >2 s progress-extended drain. The recorder drains
    /// server->herdr frames until the session ends.
    R8SlowDrain,
    /// R8 t32: complete the hello exchange and read the attach request frame,
    /// then park forever WITHOUT sending the attach reply, leaving the serve
    /// worker blocked in `open_attach` while holding its in-flight guard.
    /// Each parked connection increments `parked`.
    T32Park,
    /// R9 t33: RESIZE 120x40 + one small DATA marker, settle 800 ms so the
    /// client completes a pre-close Ping/Pong parity exchange, then a
    /// channel-7 WIRE_CLOSE carrying the t33 reason. The close-write instant
    /// is published on the shared close mark for evidence; the recorder
    /// drains server->herdr frames until the session ends.
    R9PingSpam,
    /// R10 t35: RESIZE 120x40 + one t35 DATA marker, then gate the terminal
    /// WIRE_CLOSE on the process-global `T35_CLOSE_TARGET_WALL_MS` wall target
    /// (computed from the short-TTL viewer's decoded deadline D) so the
    /// close-grace anchor starts ~1.7 s before D and the deadline wins. The
    /// close-write instant is published on the shared close mark.
    R10DeadlineClose,
    /// R10 t36: RESIZE 120x40 + one t36 DATA marker, a short settle so the
    /// concurrent wave's reads are ordered, then a channel-7 WIRE_CLOSE with
    /// the t36 reason; the recorder drains until the session ends. Used by
    /// the concurrent handoff wave to exercise the full
    /// handle_stream -> serve-attach GuardedUpgrade lifetime.
    R10Handoff,
}

#[derive(Clone, Debug)]
struct RecFrame {
    conn: u64,
    channel: u32,
    kind: u8,
    payload: Vec<u8>,
}

struct FakeHerdr {
    sock: PathBuf,
    records: Arc<Mutex<Vec<RecFrame>>>,
    hellos: Arc<AtomicU64>,
    framed: Arc<AtomicU64>,
    /// Every one-shot JSON-RPC line received on a non-hello connection
    /// (i.e. `terminal.get` calls), including refusal scripts.
    rpc_calls: Arc<AtomicU64>,
    /// R8 t32: number of T32Park connections that reached the post-attach-
    /// request park point (the serve worker is blocked in open_attach).
    parked: Arc<AtomicU64>,
    /// R15: roster of every armed park as `conn=<uds-conn-id>:<terminal>`,
    /// recorded at the same point as `parked` so a barrier timeout names the
    /// exact holder terminal(s) that never reached the fake.
    parked_terminals: Arc<Mutex<Vec<String>>>,
    /// R8 t31: test-process monotonic instant at which the R8SlowDrain fake
    /// wrote its terminal WIRE_CLOSE frame (same clock as the test thread).
    r8_close_mark: Arc<Mutex<Option<Instant>>>,
    /// R8 t32: phase gate for the T32Park script. Before the test arms it,
    /// T32Park connections complete the attach handshake normally (the ticket
    /// POST route itself calls `open_attach` as its observability check, so
    /// the 16 ticket mints must succeed). After arming, every new attach
    /// connection withholds the attach reply and parks forever, holding the
    /// serve worker blocked in `open_attach`.
    t32_park_armed: Arc<AtomicBool>,
    _listener: UnixListener,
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

fn read_wire_frame<R: Read>(reader: &mut R) -> io::Result<(u32, u8, Vec<u8>)> {
    let mut header = [0_u8; WIRE_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let channel = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let kind = header[4];
    let length = usize::try_from(u32::from_le_bytes(header[5..9].try_into().unwrap()))
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "wire length overflows usize"))?;
    let mut payload = vec![0_u8; length];
    reader.read_exact(&mut payload)?;
    Ok((channel, kind, payload))
}

fn record_frame(
    records: &Arc<Mutex<Vec<RecFrame>>>,
    conn: u64,
    channel: u32,
    kind: u8,
    payload: &[u8],
) {
    records
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(RecFrame {
            conn,
            channel,
            kind,
            payload: payload.to_vec(),
        });
}

fn record_loop<R: Read>(reader: R, conn: u64, records: &Arc<Mutex<Vec<RecFrame>>>) {
    let mut reader = reader;
    while let Ok((channel, kind, payload)) = read_wire_frame(&mut reader) {
        record_frame(records, conn, channel, kind, &payload);
    }
}

/// Credential embedded in the t18 fake `terminal.get` refusal message. The
/// production redactor must scrub it before the text reaches the HTTP body
/// or either serve log.
const T18_REFUSAL_SECRET: &str = "qa460R3CLISECRET7kQ2mX9";

fn handle_fake_conn(
    mut stream: UnixStream,
    conn: u64,
    records: &Arc<Mutex<Vec<RecFrame>>>,
    hellos: &Arc<AtomicU64>,
    framed: &Arc<AtomicU64>,
    rpc_calls: &Arc<AtomicU64>,
    parked: &Arc<AtomicU64>,
    parked_terminals: &Arc<Mutex<Vec<String>>>,
    r8_close_mark: &Arc<Mutex<Option<Instant>>>,
    t32_park_armed: &Arc<AtomicBool>,
    script: ScriptKind,
) {
    let outcome: io::Result<()> = (|| {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut hello = String::new();
        reader.read_line(&mut hello)?;
        if !hello.contains("\"method\":\"hello\"") {
            // One-shot JSON-RPC (`terminal.get`): count every call so stall
            // tests can prove the ticket route never reached herdr.
            rpc_calls.fetch_add(1, Ordering::Relaxed);
            if script == ScriptKind::TerminalGetRefusal {
                // The message carries a bearer credential, JSON-escaped LF/TAB/
                // ESC control bytes and a 600-char padding run. The production
                // `bounded_attach_text` path must redact the credential,
                // escape the controls and cap the result. In this Rust source
                // `\\n` etc. are the two JSON-escape bytes the fake writes.
                let padding = "Y".repeat(600);
                let reply = format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32000,\
                     \"data\":{{\"kind\":\"busy\"}},\
                     \"message\":\"terminal.get refused Authorization: Bearer \
                     {T18_REFUSAL_SECRET}\\nsecond\\tline\\u001b[31mRED {padding}\"}}}}\n"
                );
                stream.write_all(reply.as_bytes())?;
                stream.flush()?;
                return Ok(());
            }
            // Answer as a Spawn-managed terminal regardless of the requested
            // address segment.
            let term = extract_json_string(&hello, "terminal").unwrap_or_else(|| "qa460a".into());
            let reply = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"address\":\"{term}\",\
                 \"labels\":{{\"spawn_owner\":\"qa460-r3-owner\",\"spawn_terminal\":\"{term}\"}},\
                 \"cols\":80,\"rows\":24,\"state\":{{\"state\":\"live\",\"pid\":4242}}}}}}\n"
            );
            stream.write_all(reply.as_bytes())?;
            stream.flush()?;
            return Ok(());
        }
        hellos.fetch_add(1, Ordering::Relaxed);
        stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"framed\":true}}\n")?;
        stream.flush()?;

        let (channel, kind, payload) = read_wire_frame(&mut reader)?;
        record_frame(records, conn, channel, kind, &payload);
        framed.fetch_add(1, Ordering::Relaxed);

        if script == ScriptKind::T32Park {
            if t32_park_armed.load(Ordering::Acquire) {
                // Armed phase: the attach request frame has been read and the
                // production `open_attach` worker is blocked waiting for the
                // attach reply. Count the park and hold both UDS fds open
                // forever; the detached thread dies with the test process and
                // the serve child is SIGKILLed by Harness::Drop while its
                // workers are stuck here (the open deadline is ~10 s and the
                // t32 critical section finishes in a few seconds).
                let parked_total = parked.fetch_add(1, Ordering::Relaxed) + 1;
                let parked_terminal =
                    extract_json_string(&String::from_utf8_lossy(&payload), "terminal")
                        .unwrap_or_else(|| "unknown".to_string());
                parked_terminals
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("conn={conn}:{parked_terminal}"));
                eprintln!(
                    "qa460-r3 fake park: uds_conn={conn} terminal={parked_terminal} total={parked_total}"
                );
                loop {
                    thread::sleep(Duration::from_hours(1));
                }
            }
            // Pre-arm phase: this connection is a ticket-mint observability
            // probe (the ticket POST route itself calls `open_attach` before
            // minting) or a startup probe. Complete the attach handshake
            // exactly like the Idle script and drain server frames until EOF
            // so all 16 ticket mints return 200 before the test arms the gate.
            let attach_reply =
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"channel\":7,\"resize_notifications\":true}}";
            stream.write_all(&wire_frame(0, WIRE_DATA, attach_reply))?;
            stream.flush()?;
            record_loop(reader, conn, records);
            return Ok(());
        }

        let attach_reply =
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"channel\":7,\"resize_notifications\":true}}";
        stream.write_all(&wire_frame(0, WIRE_DATA, attach_reply))?;
        stream.flush()?;

        match script {
            ScriptKind::Idle => {
                record_loop(reader, conn, records);
            }
            ScriptKind::Ordered => {
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                for chunk in [
                    b"ORD-1".as_slice(),
                    b"ORD-2".as_slice(),
                    b"ORD-3".as_slice(),
                ] {
                    stream.write_all(&wire_frame(7, WIRE_DATA, chunk))?;
                }
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::AckSeq => {
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [100_u16.to_le_bytes(), 30_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"ack-part-one:"))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"ack-part-two!!"))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::Sigterm => {
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"QA460-SIGTERM-DATA"))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::HalfClose => {
                // Emit the resize (drives the ready Text with cols/rows) and
                // one queued output DATA frame, then keep draining the
                // server->herdr frames (CLOSE/CREDIT) until the server ends
                // the attach stream after the client half-closes.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"QA460-R6-HALFCLOSE-DATA"))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::R7HerdrCloseReason => {
                // R7 t27 Case A: a graceful herdr WIRE_CLOSE with a realistic
                // reason after two complete terminal DATA frames. The R7
                // PreserveQueued arm must flush ready + both DATA frames and
                // only then append the 1000 Close carrying this exact reason.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"QA460-T27-TERMINAL-ONE"))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"QA460-T27-TERMINAL-TWO"))?;
                stream.write_all(&wire_frame(7, WIRE_CLOSE, b"terminal connection closed"))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::R7HerdrEof => {
                // R7 t27 Case B: complete RESIZE + DATA, then signal a clean
                // UDS EOF by half-closing the fake's WRITE side (a FIN to the
                // serve's herdr reader) while the recorder keeps draining
                // server->fake frames on the cloned read fd. Dropping both
                // fds outright would make the session's teardown ch7 CLOSE
                // hit a closed socket and stay unobservable; the half-close
                // mirrors a herdr core that stops producing output while the
                // boundary detach frame can still arrive. The session's
                // herdr-eof arm preserves the queued output and closes the WS
                // with the fixed `terminal connection closed` reason.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, b"QA460-T27-TERMINAL-EOF"))?;
                stream.flush()?;
                stream.shutdown(Shutdown::Write)?;
                let _ = recorder.join();
            }
            ScriptKind::R7FinLarge => {
                // R7 t28: one ~3 MiB DATA frame on the herdr wire (the relay
                // fragments it at 16 KiB into 192 WS binary frames). The
                // client gates its reads and bare-FINs while the tail is still
                // queued in WsOut; the recorder keeps draining server frames so
                // the session's ch7 CLOSE is recorded.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                let payload = vec![0x5A_u8; R7_FIN_PAYLOAD_LEN];
                stream.write_all(&wire_frame(7, WIRE_DATA, &payload))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::R8SlowDrain => {
                // R8 t31: RESIZE 120x40 drives the ready Text; then a HEAD
                // marker, one ~2 MiB patterned DATA frame (128 x 16 KiB WS
                // fragments), a TAIL marker, and the terminal WIRE_CLOSE. The
                // close-write instant is published to the test as the anchor
                // for the >2 s progress-extended drain measurement. The
                // recorder keeps draining server->herdr frames so the
                // session's boundary ch7 CLOSE is recorded.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, T31_HEAD_MARKER))?;
                let big = vec![T31_PATTERN; T31_SLOW_PAYLOAD_LEN];
                stream.write_all(&wire_frame(7, WIRE_DATA, &big))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, T31_TAIL_MARKER))?;
                r8_close_mark
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(Instant::now());
                stream.write_all(&wire_frame(7, WIRE_CLOSE, T31_CLOSE_REASON))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::R9PingSpam => {
                // R9 t33: a small deterministic output sequence followed by a
                // deliberate settle so the client's Phase-A Ping/Pong exchange
                // lands BEFORE the terminal Close is written. The close mark
                // reuses the generic terminal-close instant slot (this
                // Harness owns its own FakeHerdr, so there is no cross-test
                // contamination). The recorder keeps draining server->herdr
                // frames so the session's boundary ch7 CLOSE is recorded.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, T33_DATA_MARKER))?;
                stream.flush()?;
                thread::sleep(T33_PRE_CLOSE_SETTLE);
                r8_close_mark
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(Instant::now());
                stream.write_all(&wire_frame(7, WIRE_CLOSE, T33_CLOSE_REASON))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::R10DeadlineClose => {
                // R10 t35: output sequence first (the client reads ready +
                // marker before the gated Close), then wait for the
                // test-computed wall target so the Close/grace alignment is
                // exact by construction rather than a fixed-settle race.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, T35_DATA_MARKER))?;
                stream.flush()?;
                let target = T35_CLOSE_TARGET_WALL_MS.load(Ordering::Acquire);
                if target == 0 {
                    thread::sleep(Duration::from_secs(1));
                } else {
                    // Cap the gate wait so a misconfigured target can never
                    // pin a fake connection thread for the whole process.
                    let gate_deadline = Instant::now() + Duration::from_secs(30);
                    while wall_now_ms() < target && Instant::now() < gate_deadline {
                        thread::sleep(T35_GATE_POLL);
                    }
                }
                r8_close_mark
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .replace(Instant::now());
                stream.write_all(&wire_frame(7, WIRE_CLOSE, T35_CLOSE_REASON))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::R10Handoff => {
                // R10 t36: a compact ordered session for the concurrent
                // handoff wave. The 120 ms settle gives every wave client a
                // deterministic marker-before-Close ordering under contention.
                let recorder_records = Arc::clone(records);
                let recorder = thread::spawn(move || record_loop(reader, conn, &recorder_records));
                let resize_payload = [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat();
                stream.write_all(&wire_frame(7, WIRE_RESIZE, &resize_payload))?;
                stream.write_all(&wire_frame(7, WIRE_DATA, T36_DATA_MARKER))?;
                stream.flush()?;
                thread::sleep(Duration::from_millis(120));
                stream.write_all(&wire_frame(7, WIRE_CLOSE, T36_CLOSE_REASON))?;
                stream.flush()?;
                let _ = recorder.join();
            }
            ScriptKind::T32Park => {
                // Handled by the dedicated park branch immediately after the
                // attach-request frame above; that branch diverges (parks the
                // conn thread for the process lifetime), so this arm is
                // unreachable and exists only for exhaustiveness.
                unreachable!("T32Park diverges in the post-attach park branch");
            }
            ScriptKind::Truncate => {
                // A partial 9-byte header (5 bytes) followed by EOF: the
                // server must surface a truncation error and close 1011.
                stream.write_all(&[7_u8, 0, 0, 0, WIRE_RESIZE])?;
                stream.flush()?;
                drop(reader);
                drop(stream);
            }
            ScriptKind::TerminalGetRefusal => {
                // The refusal is served on the one-shot JSON-RPC branch
                // above and returns before the hello/attach handshake; if a
                // hello connection ever carries this script, drain it.
                record_loop(reader, conn, records);
            }
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        eprintln!("qa460-r3 fake herdr connection {conn} ended: {error}");
    }
}

impl FakeHerdr {
    fn start(dir: &Path, script: ScriptKind) -> io::Result<Self> {
        let sock = dir.join("h.sock");
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock)?;
        let accept_listener = listener.try_clone()?;
        let records = Arc::new(Mutex::new(Vec::new()));
        let hellos = Arc::new(AtomicU64::new(0));
        let framed = Arc::new(AtomicU64::new(0));
        let rpc_calls = Arc::new(AtomicU64::new(0));
        let parked = Arc::new(AtomicU64::new(0));
        let parked_terminals = Arc::new(Mutex::new(Vec::new()));
        let r8_close_mark = Arc::new(Mutex::new(None::<Instant>));
        let t32_park_armed = Arc::new(AtomicBool::new(false));
        let accept_records = Arc::clone(&records);
        let accept_hellos = Arc::clone(&hellos);
        let accept_framed = Arc::clone(&framed);
        let accept_rpc_calls = Arc::clone(&rpc_calls);
        let accept_parked = Arc::clone(&parked);
        let accept_parked_terminals = Arc::clone(&parked_terminals);
        let accept_close_mark = Arc::clone(&r8_close_mark);
        let accept_t32_armed = Arc::clone(&t32_park_armed);
        thread::Builder::new()
            .name("qa460-r3-fake-herdr-accept".to_string())
            .spawn(move || {
                while let Ok((stream, _)) = accept_listener.accept() {
                    let conn = CONN_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let records = Arc::clone(&accept_records);
                    let hellos = Arc::clone(&accept_hellos);
                    let framed = Arc::clone(&accept_framed);
                    let rpc_calls = Arc::clone(&accept_rpc_calls);
                    let parked = Arc::clone(&accept_parked);
                    let parked_terminals = Arc::clone(&accept_parked_terminals);
                    let r8_close_mark = Arc::clone(&accept_close_mark);
                    let t32_park_armed = Arc::clone(&accept_t32_armed);
                    let handler = thread::Builder::new()
                        .name(format!("qa460-r3-fake-conn-{conn}"))
                        .spawn(move || {
                            handle_fake_conn(
                                stream,
                                conn,
                                &records,
                                &hellos,
                                &framed,
                                &rpc_calls,
                                &parked,
                                &parked_terminals,
                                &r8_close_mark,
                                &t32_park_armed,
                                script,
                            );
                        });
                    if let Err(error) = handler {
                        // A handler spawn failure must be visible and must not
                        // kill the accept loop: log it and keep accepting the
                        // remaining connections. The accepted stream is dropped
                        // with the failed spawn closure.
                        eprintln!(
                            "qa460-r3 fake herdr connection {conn} handler thread spawn failed: {error}"
                        );
                    }
                }
                // `accept()` only returns Err on a real listener failure; the
                // normal detached-thread lifetime blocks here until the test
                // process exits. Log instead of exiting the accept loop
                // silently so a frozen park barrier is diagnosable.
                eprintln!(
                    "qa460-r3 fake herdr accept loop exited for script={script:?}; \
                     no further UDS connections will be accepted"
                );
            })?;
        Ok(Self {
            sock,
            records,
            hellos,
            framed,
            rpc_calls,
            parked,
            parked_terminals,
            r8_close_mark,
            t32_park_armed,
            _listener: listener,
        })
    }

    fn path(&self) -> &Path {
        &self.sock
    }

    fn records(&self) -> Vec<RecFrame> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn hello_count(&self) -> u64 {
        self.hellos.load(Ordering::Relaxed)
    }

    fn framed_count(&self) -> u64 {
        self.framed.load(Ordering::Relaxed)
    }

    fn rpc_count(&self) -> u64 {
        self.rpc_calls.load(Ordering::Relaxed)
    }

    /// R8 t32: number of fake herdr connections parked after the attach
    /// request (the matching serve workers are blocked in open_attach).
    fn parked_count(&self) -> u64 {
        self.parked.load(Ordering::Relaxed)
    }

    /// R15: snapshot of the armed-park roster, entries
    /// `conn=<uds-conn-id>:<terminal>` in park order.
    fn parked_terminals_snapshot(&self) -> Vec<String> {
        self.parked_terminals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// R8 t31: the test-process instant the slow-drain fake wrote its
    /// terminal WIRE_CLOSE, if that script ran.
    fn r8_close_started(&self) -> Option<Instant> {
        *self
            .r8_close_mark
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// R8 t32: arm the park gate. After this point every new T32Park attach
    /// connection withholds its attach reply and parks, holding the serve
    /// worker in `open_attach`. Must be called only after all ticket mints
    /// (which themselves run `open_attach`) have completed.
    fn arm_t32_park(&self) {
        self.t32_park_armed.store(true, Ordering::Release);
    }

    fn ch7_close_count(&self) -> usize {
        self.records()
            .iter()
            .filter(|frame| frame.channel == 7 && frame.kind == WIRE_CLOSE)
            .count()
    }
}

// --- Real `spawn serve` subprocess harness ----------------------------------

struct Harness {
    tag: String,
    dir: PathBuf,
    port: u16,
    /// The master `SPAWN_SERVE_TOKEN` for this serve process; lets tests
    /// mint additional fresh viewer tokens (e.g. post-deadline health).
    master: String,
    viewer: String,
    child: Child,
    fake: FakeHerdr,
    out_log: PathBuf,
    err_log: PathBuf,
}

/// Mint a real `sv1` viewer token with an explicit TTL argument accepted by
/// `spawn serve viewer-token --ttl <duration>` (e.g. `"6s"`, `"1h"`).
fn mint_viewer_token_ttl(master: &str, ttl_arg: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["serve", "viewer-token", "--ttl", ttl_arg])
        .env_clear()
        .env("PATH", "/data00/spawn-toolchain/bin:/data00/spawn-toolchain/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin:/usr/local/bin:/usr/bin:/bin")
        .env("SPAWN_SERVE_TOKEN", master)
        .output()
        .expect("run spawn serve viewer-token");
    assert!(
        output.status.success(),
        "viewer-token --ttl {ttl_arg} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("viewer token utf8")
        .trim()
        .to_string()
}

fn extract_serve_port(text: &str) -> Option<u16> {
    let needle = "http://127.0.0.1:";
    let start = text.find(needle)? + needle.len();
    let digits: String = text[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

fn wait_serve_ready(child: &mut Child, out_log: &Path, err_log: &Path) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last_log = String::new();
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            let out = fs::read_to_string(out_log).unwrap_or_default();
            let err = fs::read_to_string(err_log).unwrap_or_default();
            panic!("spawn serve exited early with {status}\nstdout:\n{out}\nstderr:\n{err}");
        }
        if let Ok(text) = fs::read_to_string(out_log) {
            if let Some(port) = extract_serve_port(&text) {
                return port;
            }
            last_log = text;
        }
        assert!(
            Instant::now() < deadline,
            "serve ready timeout; log:\n{last_log}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

impl Harness {
    fn start(tag: &str, script: ScriptKind, web_files: Vec<(String, Vec<u8>)>) -> Self {
        Self::start_with_ttl(tag, script, web_files, "1h")
    }

    /// Start a serve with a viewer token minted under `ttl_arg` (e.g. `"6s"`
    /// for the t35 principal-deadline tooth). The serve process itself is
    /// unchanged; only the harness's initial `viewer` credential is short.
    fn start_with_ttl(
        tag: &str,
        script: ScriptKind,
        web_files: Vec<(String, Vec<u8>)>,
        ttl_arg: &str,
    ) -> Self {
        let dir = unique_dir(tag);
        for (name, bytes) in web_files {
            let path = dir.join("web").join(name);
            fs::write(&path, bytes).expect("write harness web file");
        }
        let fake = FakeHerdr::start(&dir, script).expect("start fake herdr");
        let master = format!(
            "qa460r3master-{}-{}",
            std::process::id(),
            RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let out_log = dir.join("serve.out");
        let err_log = dir.join("serve.err");
        let out_file = fs::File::create(&out_log).expect("create serve.out");
        let err_file = fs::File::create(&err_log).expect("create serve.err");
        let bin = env!("CARGO_BIN_EXE_spawn");
        let child = Command::new(bin)
            .args([
                "serve",
                "--address",
                "127.0.0.1:0",
                "--web",
                dir.join("web").to_str().expect("utf8 web dir"),
            ])
            .env_clear()
            .env(
                "PATH",
                "/data00/spawn-toolchain/bin:/data00/spawn-toolchain/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin:/usr/local/bin:/usr/bin:/bin",
            )
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", dir.join("xdg"))
            .env("SPAWN_SERVE_TOKEN", &master)
            .env("HC_SOCKET", fake.path())
            .env("RUST_BACKTRACE", "1")
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .spawn()
            .expect("spawn serve");
        let mut child = child;
        let port = wait_serve_ready(&mut child, &out_log, &err_log);
        let viewer = mint_viewer_token_ttl(&master, ttl_arg);
        Harness {
            tag: tag.to_string(),
            dir,
            port,
            master,
            viewer,
            child,
            fake,
            out_log,
            err_log,
        }
    }

    /// Mint an additional viewer token under this harness's master token.
    fn mint_viewer_token_ttl(&self, ttl_arg: &str) -> String {
        mint_viewer_token_ttl(&self.master, ttl_arg)
    }

    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn records(&self) -> Vec<RecFrame> {
        self.fake.records()
    }

    fn ch7_close_count(&self) -> usize {
        self.fake.ch7_close_count()
    }

    fn mint_ticket(&self, address: &str) -> String {
        self.mint_ticket_with_token(address, &self.viewer)
    }

    /// Mint an attach ticket with an explicit viewer token (used by t35 after
    /// the harness's short-TTL viewer has expired, to prove the auth/ticket
    /// path still works with a fresh long-TTL credential).
    fn mint_ticket_with_token(&self, address: &str, viewer: &str) -> String {
        let reply = RawReq::post(&format!("/api/agents/{address}/attach-ticket"))
            .header("Host", &self.host())
            .header("Origin", &self.origin())
            .bearer(viewer)
            .header("Connection", "close")
            .send(self.port)
            .expect("ticket POST");
        assert_eq!(
            reply.status,
            200,
            "ticket mint for {address} failed: {}",
            reply.text()
        );
        let ticket = extract_json_string(&reply.text(), "ticket").expect("ticket field");
        assert_eq!(ticket.len(), 43, "ticket token length: {ticket}");
        assert!(
            ticket
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "ticket alphabet: {ticket}"
        );
        ticket
    }

    fn send_sigterm(&mut self) {
        let status = Command::new("/bin/kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("send SIGTERM via /bin/kill");
        assert!(status.success(), "kill -TERM failed: {status}");
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn err_text(&self) -> String {
        fs::read_to_string(&self.err_log).unwrap_or_default()
    }

    fn out_text(&self) -> String {
        fs::read_to_string(&self.out_log).unwrap_or_default()
    }

    fn rpc_count(&self) -> u64 {
        self.fake.rpc_count()
    }

    fn dump_evidence(&self) {
        let ev = evidence_dir(&self.tag);
        let _ = fs::copy(&self.out_log, ev.join("serve.out"));
        let _ = fs::copy(&self.err_log, ev.join("serve.err"));
        let records = self.fake.records();
        let mut jsonl = String::new();
        for frame in &records {
            writeln!(
                jsonl,
                "{{\"conn\":{},\"channel\":{},\"kind\":{},\"len\":{},\"hex\":\"{}\"}}",
                frame.conn,
                frame.channel,
                frame.kind,
                frame.payload.len(),
                hex_encode(&frame.payload)
            )
            .expect("write evidence jsonl line");
        }
        let _ = fs::write(ev.join("fake-frames.jsonl"), jsonl);
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        thread::sleep(Duration::from_millis(150));
        self.dump_evidence();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

// === t01: ticket auth/origin fail-closed + CL:0 keep-alive ==================

#[test]
fn qa460_t01_ticket_auth_origin_and_cl0_keepalive() {
    let h = Harness::start("t01-auth", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";

    // No credentials -> 401 with the Bearer challenge; auth runs before the
    // body-length gate, so a declared huge body would not change the verdict.
    let no_auth = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .header("Connection", "close")
        .declare_length(100_000)
        .send(port)
        .expect("no-auth probe");
    assert_eq!(no_auth.status, 401, "{}", no_auth.text());
    assert!(
        no_auth.text().contains("unauthorized"),
        "{}",
        no_auth.text()
    );
    assert!(
        no_auth
            .header("www-authenticate")
            .is_some_and(|value| value.to_ascii_lowercase().contains("bearer")),
        "expected WWW-Authenticate: Bearer, headers={:?}",
        no_auth.headers
    );

    // Wrong bearer -> 401.
    let wrong_bearer = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer("qa460-r3-wrong-bearer-0000000000000000000000")
        .header("Connection", "close")
        .send(port)
        .expect("wrong-bearer probe");
    assert_eq!(wrong_bearer.status, 401, "{}", wrong_bearer.text());
    assert!(
        wrong_bearer.text().contains("unauthorized"),
        "{}",
        wrong_bearer.text()
    );

    // `Origin: null` is an opaque origin and must be rejected.
    let null_origin = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", "null")
        .bearer(&h.viewer)
        .header("Connection", "close")
        .send(port)
        .expect("null origin probe");
    assert_eq!(null_origin.status, 403, "{}", null_origin.text());
    assert!(
        null_origin.text().contains("origin"),
        "{}",
        null_origin.text()
    );

    // Origin carrying a path is not a canonical same-origin key.
    let path_origin = format!("{origin}/some/path");
    let path_origin_reply = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &path_origin)
        .bearer(&h.viewer)
        .header("Connection", "close")
        .send(port)
        .expect("path origin probe");
    assert_eq!(
        path_origin_reply.status,
        403,
        "{}",
        path_origin_reply.text()
    );

    // Origin port differs from the Host authority.
    let wrong_port_origin = format!("http://127.0.0.1:{}", port.wrapping_add(1));
    let wrong_port = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &wrong_port_origin)
        .bearer(&h.viewer)
        .header("Connection", "close")
        .send(port)
        .expect("wrong-port origin probe");
    assert_eq!(wrong_port.status, 403, "{}", wrong_port.text());

    // Foreign origin with our Host.
    let foreign = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", "http://evil.example.com")
        .bearer(&h.viewer)
        .header("Connection", "close")
        .send(port)
        .expect("foreign origin probe");
    assert_eq!(foreign.status, 403, "{}", foreign.text());

    // Duplicate Origin headers -> strict parser rejects.
    let dup_origin = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .header("Connection", "close")
        .send(port)
        .expect("dup origin probe");
    assert_eq!(dup_origin.status, 403, "{}", dup_origin.text());

    // Duplicate Host headers -> strict parser rejects.
    let dup_host = RawReq::post(path)
        .header("Host", &host)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .header("Connection", "close")
        .send(port)
        .expect("dup host probe");
    assert_eq!(dup_host.status, 403, "{}", dup_host.text());

    // Two `Content-Length: 0` POSTs on ONE keep-alive connection: both 200,
    // neither answer carries `Connection: close`, tickets are distinct.
    let mut conn = Conn::connect(port).expect("keep-alive connection");
    let empty_post = || {
        http_request_bytes(
            "POST",
            path,
            "1.1",
            &[
                ("Host".to_string(), host.clone()),
                ("Origin".to_string(), origin.clone()),
                ("Authorization".to_string(), format!("Bearer {}", h.viewer)),
                ("Content-Length".to_string(), "0".to_string()),
            ],
            &[],
        )
    };
    conn.write_all(&empty_post()).expect("first CL:0 POST");
    let reply_one = conn.read_reply().expect("first CL:0 reply");
    assert_eq!(reply_one.status, 200, "CL:0 #1: {}", reply_one.text());
    assert!(
        !reply_one
            .header("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close")),
        "CL:0 answer must stay keep-alive: {:?}",
        reply_one.headers
    );
    let ticket_one = extract_json_string(&reply_one.text(), "ticket").expect("ticket 1");
    assert_eq!(ticket_one.len(), 43);

    conn.write_all(&empty_post()).expect("second CL:0 POST");
    let reply_two = conn.read_reply().expect("second CL:0 reply");
    assert_eq!(reply_two.status, 200, "CL:0 #2: {}", reply_two.text());
    assert!(
        !reply_two
            .header("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close")),
        "CL:0 answer must stay keep-alive: {:?}",
        reply_two.headers
    );
    let ticket_two = extract_json_string(&reply_two.text(), "ticket").expect("ticket 2");
    assert_eq!(ticket_two.len(), 43);
    assert_ne!(ticket_one, ticket_two, "tickets must be unique");
    drop(conn);

    // Both mints completed the framed fake-herdr hello handshake.
    assert!(
        wait_until(Duration::from_secs(8), || h.fake.hello_count() >= 2),
        "expected >=2 fake herdr hellos, got {}",
        h.fake.hello_count()
    );
}

// === t02: ticket body limits, chunked handling ===============================

#[test]
fn qa460_t02_ticket_body_limits_and_chunked() {
    let mut h = Harness::start("t02-body", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";

    // Every expectation is collected so one run exposes the whole
    // body-limit/close matrix instead of aborting at the first red. The
    // strict wire `Connection: close` teeth on the refuse paths encode the
    // R5 terminal-response contract (raw HTTP/1.1 terminal reply followed by
    // the relay sentinel close, or the relay's own raw framing refusal).
    // Under R5 the ticket route rejects EVERY Transfer-Encoding request with
    // a terminal 411 before the chunk decoder or body cap is engaged; the
    // declared-CL cases below keep the 413 body-limit coverage.
    let mut problems = Vec::new();
    let require_wire_close = |label: &str, reply: &HttpReply, problems: &mut Vec<String>| {
        if !reply
            .header("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"))
        {
            problems.push(format!(
                "{label} must carry a literal wire `Connection: close`; raw head:\n{}",
                reply.raw_head_text()
            ));
        }
    };

    // Case 1: declared + sent 5000 bytes (> 4096) -> 413 + true wire close.
    let too_big = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .header("Connection", "close")
        .body(vec![b'x'; 5000])
        .send(port)
        .expect("oversized body probe");
    if too_big.status != 413 {
        problems.push(format!(
            "case1 oversized: expected 413, got {}: {}",
            too_big.status,
            too_big.text()
        ));
    }
    if !too_big.text().contains("too large") {
        problems.push(format!(
            "case1 oversized 413 body missing 'too large': {}",
            too_big.text()
        ));
    }
    require_wire_close("case1 oversized 413", &too_big, &mut problems);

    // Headers-only request declaring 100000 bytes with NO body: the server
    // refuses immediately with 413 + close and the whole JSON answer must be
    // readable (the 500 ms refuse deadline must not RST before the read).
    let declared_huge = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .header("Connection", "close")
        .declare_length(100_000)
        .send(port)
        .expect("headers-only huge CL probe");
    if declared_huge.status != 413 {
        problems.push(format!(
            "case2 declared-huge: expected 413, got {}: {}",
            declared_huge.status,
            declared_huge.text()
        ));
    }
    if !declared_huge.text().contains("too large") {
        problems.push(format!(
            "case2 declared-huge 413 body missing 'too large': {}",
            declared_huge.text()
        ));
    }
    require_wire_close("case2 declared-huge 413", &declared_huge, &mut problems);
    if declared_huge.body.len() <= 20 {
        problems.push(format!(
            "case2 declared-huge full 413 body must be readable, got {} bytes",
            declared_huge.body.len()
        ));
    }

    // Case 3 (R5 contract): a small valid chunked body on a request carrying
    // `Connection: close` no longer reaches the chunk decoder or the ticket
    // mint — ANY Transfer-Encoding on the ticket route is a terminal 411
    // with a literal `Connection: close`, and the peer sees a clean EOF.
    let small_chunk = b"qa460-r3-chunked-small-body";
    let mut chunk_conn = Conn::connect(port).expect("chunked-small connect");
    let chunk_req = chunked_ticket_request(port, path, &origin, &h.viewer, small_chunk);
    chunk_conn
        .write_all(&chunk_req)
        .expect("chunked-small write");
    let chunked_small = chunk_conn.read_reply().expect("chunked-small reply");
    if chunked_small.status != 411 {
        problems.push(format!(
            "case3 chunked-small: R5 expects 411, got {}: {}",
            chunked_small.status,
            chunked_small.text()
        ));
    }
    if !chunked_small.text().contains("Transfer-Encoding") {
        problems.push(format!(
            "case3 chunked-small 411 body must name Transfer-Encoding: {}",
            chunked_small.text()
        ));
    }
    require_wire_close("case3 chunked-small 411", &chunked_small, &mut problems);
    // No minted ticket may ride the refusal: the error message itself names
    // the ticket route, so match the JSON `ticket` field / ticket prefix
    // rather than the bare word. The zero-RPC/hello assertions below are the
    // structural proof that no mint path ran.
    if extract_json_string(&chunked_small.text(), "ticket").is_some()
        || chunked_small
            .body
            .windows(TICKET_PREFIX.len())
            .any(|window| window == TICKET_PREFIX.as_bytes())
    {
        problems.push("case3 TE refusal body must not carry a minted ticket".into());
    }
    match chunk_conn.wait_close(Duration::from_secs(5)) {
        close if close.is_terminal() => {}
        close => problems.push(format!(
            "case3 chunked-small 411 connection must close orderly: {}",
            close.describe()
        )),
    }
    drop(chunk_conn);

    // Case 3b: the same TE refusal on a keep-alive-style request with NO
    // `Connection: close` header and a split multi-chunk body: the terminal
    // raw head still forces `Connection: close` and the relay closes in
    // order (the client's keep-alive preference cannot override the gate).
    let split_chunks: [&[u8]; 3] = [b"qa460-", b"split-chunk-", b"small-body"];
    let mut ka_chunk_conn = Conn::connect(port).expect("chunked-keepalive connect");
    let ka_chunk_req = chunked_ticket_keepalive(port, path, &origin, &h.viewer, &split_chunks);
    ka_chunk_conn
        .write_all(&ka_chunk_req)
        .expect("chunked-keepalive write");
    let ka_chunk_reply = ka_chunk_conn.read_reply().expect("chunked-keepalive reply");
    if ka_chunk_reply.status != 411 {
        problems.push(format!(
            "case3b keep-alive chunked: expected 411, got {}: {}",
            ka_chunk_reply.status,
            ka_chunk_reply.text()
        ));
    }
    require_wire_close(
        "case3b keep-alive chunked 411",
        &ka_chunk_reply,
        &mut problems,
    );
    match ka_chunk_conn.wait_close(Duration::from_secs(5)) {
        close if close.is_terminal() => {}
        close => problems.push(format!(
            "case3b keep-alive chunked 411 must terminate: {}",
            close.describe()
        )),
    }
    drop(ka_chunk_conn);

    // Case 4: a chunked body whose dechunked payload would exceed 4096 is
    // rejected even earlier under R5: the TE gate (411) fires before the
    // body cap tripwire or the chunk decoder is engaged.
    let big_chunk = vec![b'Z'; 5000];
    let chunked_big = raw_http_exchange(
        port,
        &chunked_ticket_request(port, path, &origin, &h.viewer, &big_chunk),
    );
    if chunked_big.status != 411 {
        problems.push(format!(
            "case4 chunked-big: R5 expects TE 411 (gate before body cap), got {}: {}",
            chunked_big.status,
            chunked_big.text()
        ));
    }
    if !chunked_big.text().contains("Transfer-Encoding") {
        problems.push(format!(
            "case4 chunked-big 411 body missing 'Transfer-Encoding': {}",
            chunked_big.text()
        ));
    }
    require_wire_close("case4 chunked-big 411", &chunked_big, &mut problems);

    // Case 5: malformed chunk-size syntax (`ZZZ`). The relay framing guard
    // rejects the bad size line, but the valid header block was already
    // forwarded and the route's strict TE admission answers terminal 411
    // first; the relay's parked raw 400 is superseded by the ordered
    // terminal close. The wire contract is therefore a clean 411 + close
    // with no hang and no chunk-decoder engagement.
    let malformed = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {}\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\
         \r\n\
         ZZZ\r\n\r\n",
        h.viewer
    );
    let mut malformed_conn = Conn::connect(port).expect("malformed-chunk connect");
    malformed_conn
        .write_all(malformed.as_bytes())
        .expect("malformed-chunk write");
    let malformed_reply = malformed_conn.read_reply().expect("malformed-chunk reply");
    if malformed_reply.status != 411 {
        problems.push(format!(
            "case5 malformed chunk: expected R5 TE 411 on the wire, got {}: {}",
            malformed_reply.status,
            malformed_reply.text()
        ));
    }
    if !malformed_reply.text().contains("Transfer-Encoding") {
        problems.push(format!(
            "case5 malformed chunk reply missing TE message: {}",
            malformed_reply.text()
        ));
    }
    require_wire_close(
        "case5 malformed-chunk terminal 411",
        &malformed_reply,
        &mut problems,
    );
    match malformed_conn.wait_close(Duration::from_secs(5)) {
        close if close.is_terminal() => {}
        close => problems.push(format!(
            "case5 malformed-chunk must close without hanging: {}",
            close.describe()
        )),
    }
    drop(malformed_conn);

    // None of the refusal arms above may have contacted the fake herdr or
    // opened a framed attach: every verdict is emitted at/before the TE and
    // body gates (the healthy mint below is the first herdr contact).
    if h.rpc_count() != 0 {
        problems.push(format!(
            "t02 refusal matrix produced {} fake-herdr RPC call(s); expected 0",
            h.rpc_count()
        ));
    }
    if h.fake.hello_count() != 0 {
        problems.push(format!(
            "t02 refusal matrix opened {} hello/attach connection(s); expected 0",
            h.fake.hello_count()
        ));
    }

    // The serve process and ticket route stay healthy after the matrix.
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited during the t02 body matrix");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );

    assert!(
        problems.is_empty(),
        "t02 ticket body limits/chunked contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === t03: binding, 101 contract, replay, 4-client race ========================

/// Outcome of one racing upgrade attempt for the single-use ticket.
enum RaceOutcome {
    Won(WsReader),
    Lost(u16, String),
    Transport(String),
}

#[test]
fn qa460_t03_binding_replay_and_race() {
    let h = Harness::start("t03-race", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();

    // Ticket minted for qa460a cannot authorize qa460b -> 403 (binding is
    // checked before redemption, so the ticket stays usable afterwards).
    let ticket_a = h.mint_ticket("qa460a");
    let cross = send_upgrade_expect_error(port, "qa460b", Some(&ticket_a), &origin, None, "1.1");
    assert_eq!(cross.status, 403, "cross-terminal: {}", cross.text());
    assert!(
        cross.text().contains("different terminal address"),
        "cross-terminal body: {}",
        cross.text()
    );

    // First use: full 101 with the RFC accept vector, selected subprotocol,
    // and NO internal grant header on the client-visible wire.
    let mut first =
        open_ws(port, "qa460a", Some(&ticket_a), &origin).expect("first ticket upgrade");
    assert_eq!(first.accept(), Some(RFC_ACCEPT), "accept mismatch");
    assert_eq!(first.protocol(), Some(MAIN_PROTO), "subprotocol");
    assert!(
        !first.raw_head_lower().contains("x-spawn-upgrade-grant"),
        "grant header leaked into client 101:\n{}",
        first.raw_head_lower()
    );
    first.send_close(1000).expect("close first");
    let (code, _reason) = expect_close(&mut first, Duration::from_secs(10));
    assert_eq!(code, 1000);
    drop(first);

    // Replay the single-use ticket -> 401.
    let replay = send_upgrade_expect_error(port, "qa460a", Some(&ticket_a), &origin, None, "1.1");
    assert_eq!(replay.status, 401, "replay: {}", replay.text());
    assert!(
        replay.text().contains("already used") || replay.text().contains("invalid or expired"),
        "replay body: {}",
        replay.text()
    );

    // Four simultaneous upgrades racing for one fresh ticket: exactly one
    // 101 winner, three 401 losers.
    let race_ticket = h.mint_ticket("qa460a");
    let outcomes = thread::scope(|scope| {
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let barrier = Arc::clone(&barrier);
            let ticket = race_ticket.clone();
            let thread_origin = origin.clone();
            handles.push(scope.spawn(move || -> RaceOutcome {
                barrier.wait();
                let mut stream = match tcp_connect(port) {
                    Ok(stream) => stream,
                    Err(error) => return RaceOutcome::Transport(error.to_string()),
                };
                let request = upgrade_request_bytes(
                    port,
                    "qa460a",
                    Some(&ticket),
                    RFC_KEY,
                    &thread_origin,
                    None,
                    "1.1",
                    &[],
                );
                if stream.write_all(&request).is_err() {
                    return RaceOutcome::Transport("write failed".into());
                }
                let mut reader = BufReader::new(stream);
                let head = match read_http_head(&mut reader) {
                    Ok(head) => head,
                    Err(error) => return RaceOutcome::Transport(error.to_string()),
                };
                if head.status == 101 {
                    RaceOutcome::Won(WsReader::from_buf(reader, head))
                } else {
                    let body = read_body(&mut reader, &head);
                    RaceOutcome::Lost(head.status, String::from_utf8_lossy(&body).into_owned())
                }
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("race thread"))
            .collect::<Vec<_>>()
    });
    let mut winners = 0;
    let mut winner = None;
    let mut loser_statuses = Vec::new();
    for outcome in outcomes {
        match outcome {
            RaceOutcome::Won(ws) => {
                winners += 1;
                winner = Some(ws);
            }
            RaceOutcome::Lost(status, body) => loser_statuses.push((status, body)),
            RaceOutcome::Transport(error) => panic!("race transport error: {error}"),
        }
    }
    assert_eq!(
        winners, 1,
        "exactly one race winner; losers={loser_statuses:?}"
    );
    assert_eq!(loser_statuses.len(), 3);
    for (status, body) in &loser_statuses {
        assert_eq!(*status, 401, "race loser status: {body}");
    }
    let mut winner = winner.expect("winner ws");
    assert_eq!(winner.accept(), Some(RFC_ACCEPT));
    assert!(!winner.raw_head_lower().contains("x-spawn-upgrade-grant"));
    winner.send_close(1000).expect("winner close");
    let (code, _) = expect_close(&mut winner, Duration::from_secs(10));
    assert_eq!(code, 1000);
    drop(winner);
}

// === t04: ticket TTL expiry ==================================================

#[test]
fn qa460_t04_ticket_expiry_ttl() {
    let h = Harness::start("t04-expiry", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");

    // TICKET_TTL is 30 s; wait past it (plus scheduling margin).
    thread::sleep(Duration::from_secs(32));

    let expired = send_upgrade_expect_error(port, "qa460a", Some(&ticket), &origin, None, "1.1");
    assert_eq!(expired.status, 401, "expired ticket: {}", expired.text());
    assert!(
        expired.text().contains("invalid or expired"),
        "expired body: {}",
        expired.text()
    );
}

// === t05: upgrade header validation + grant absence + OWS ===================

#[test]
fn qa460_t05_upgrade_validation_and_grant_absent() {
    let h = Harness::start("t05-upgrade", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let target = "/api/agents/qa460a/attach";

    let headers_with = |key: &str, version: &str, conn: &str, upgrade: &str| {
        vec![
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Upgrade".to_string(), upgrade.to_string()),
            ("Connection".to_string(), conn.to_string()),
            ("Sec-WebSocket-Key".to_string(), key.to_string()),
            ("Sec-WebSocket-Version".to_string(), version.to_string()),
        ]
    };

    // Bad base64 key -> 400.
    let reply = raw_http_exchange(
        port,
        &http_request_bytes(
            "GET",
            target,
            "1.1",
            &headers_with("!!!!", "13", "Upgrade", "websocket"),
            &[],
        ),
    );
    assert_eq!(reply.status, 400, "bad b64 key: {}", reply.text());
    assert!(reply.text().contains("base64"), "{}", reply.text());

    // Key decodes to 15 bytes -> 400.
    let reply = raw_http_exchange(
        port,
        &http_request_bytes(
            "GET",
            target,
            "1.1",
            &headers_with("AAAAAAAAAAAAAAAAAAAA", "13", "Upgrade", "websocket"),
            &[],
        ),
    );
    assert_eq!(reply.status, 400, "15-byte key: {}", reply.text());
    assert!(reply.text().contains("16 bytes"), "{}", reply.text());

    // Sec-WebSocket-Version: 12 -> 400.
    let reply = raw_http_exchange(
        port,
        &http_request_bytes(
            "GET",
            target,
            "1.1",
            &headers_with(RFC_KEY, "12", "Upgrade", "websocket"),
            &[],
        ),
    );
    assert_eq!(reply.status, 400, "version 12: {}", reply.text());
    assert!(reply.text().contains("Version"), "{}", reply.text());

    // Missing Sec-WebSocket-Version -> 400.
    let mut missing_version = headers_with(RFC_KEY, "13", "Upgrade", "websocket");
    missing_version.retain(|(name, _)| name != "Sec-WebSocket-Version");
    let reply = raw_http_exchange(
        port,
        &http_request_bytes("GET", target, "1.1", &missing_version, &[]),
    );
    assert_eq!(reply.status, 400, "missing version: {}", reply.text());

    // Missing Upgrade header -> 400.
    let mut missing_upgrade = headers_with(RFC_KEY, "13", "Upgrade", "websocket");
    missing_upgrade.retain(|(name, _)| name != "Upgrade");
    let reply = raw_http_exchange(
        port,
        &http_request_bytes("GET", target, "1.1", &missing_upgrade, &[]),
    );
    assert_eq!(reply.status, 400, "missing upgrade: {}", reply.text());
    assert!(reply.text().contains("Upgrade"), "{}", reply.text());

    // Upgrade: h2c -> 400.
    let reply = raw_http_exchange(
        port,
        &http_request_bytes(
            "GET",
            target,
            "1.1",
            &headers_with(RFC_KEY, "13", "Upgrade", "h2c"),
            &[],
        ),
    );
    assert_eq!(reply.status, 400, "h2c upgrade: {}", reply.text());

    // Missing Connection header -> 400.
    let mut missing_conn = headers_with(RFC_KEY, "13", "Upgrade", "websocket");
    missing_conn.retain(|(name, _)| name != "Connection");
    let reply = raw_http_exchange(
        port,
        &http_request_bytes("GET", target, "1.1", &missing_conn, &[]),
    );
    assert_eq!(reply.status, 400, "missing connection: {}", reply.text());
    assert!(reply.text().contains("Connection"), "{}", reply.text());

    // Duplicate Connection where the FIRST lacks `upgrade`: tiny_http 0.12
    // and the production first-header rule must reject.
    let dup_conn = vec![
        ("Host".to_string(), host.clone()),
        ("Origin".to_string(), origin.clone()),
        ("Upgrade".to_string(), "websocket".to_string()),
        ("Connection".to_string(), "keep-alive".to_string()),
        ("Connection".to_string(), "Upgrade".to_string()),
        ("Sec-WebSocket-Key".to_string(), RFC_KEY.to_string()),
        ("Sec-WebSocket-Version".to_string(), "13".to_string()),
    ];
    let reply = raw_http_exchange(
        port,
        &http_request_bytes("GET", target, "1.1", &dup_conn, &[]),
    );
    assert_eq!(
        reply.status,
        400,
        "first Connection keep-alive: {}",
        reply.text()
    );

    // Bad Origin on an otherwise valid upgrade -> 403.
    let bad_origin = vec![
        ("Host".to_string(), host.clone()),
        ("Origin".to_string(), "http://evil.example.com".to_string()),
        ("Upgrade".to_string(), "websocket".to_string()),
        ("Connection".to_string(), "Upgrade".to_string()),
        ("Sec-WebSocket-Key".to_string(), RFC_KEY.to_string()),
        ("Sec-WebSocket-Version".to_string(), "13".to_string()),
    ];
    let reply = raw_http_exchange(
        port,
        &http_request_bytes("GET", target, "1.1", &bad_origin, &[]),
    );
    assert_eq!(reply.status, 403, "bad origin upgrade: {}", reply.text());

    // Positive: OWS (space/tab) around the Connection token, trailing OWS on
    // the Key, and extra trailing request headers all accepted; the 101 is
    // the RFC vector and contains no grant marker.
    let ticket = h.mint_ticket("qa460a");
    let protocol = format!("{MAIN_PROTO}, {TICKET_PREFIX}{ticket}");
    let positive_headers = vec![
        ("Host".to_string(), host.clone()),
        ("Origin".to_string(), origin.clone()),
        ("Upgrade".to_string(), "websocket".to_string()),
        ("Connection".to_string(), "\tupgrade\t".to_string()),
        ("Sec-WebSocket-Key".to_string(), format!("{RFC_KEY} ")),
        ("Sec-WebSocket-Version".to_string(), "13".to_string()),
        ("Sec-WebSocket-Protocol".to_string(), protocol),
        ("X-Qa460-Trailing".to_string(), "yes".to_string()),
        ("X-Qa460-Extra".to_string(), "qa460-r3".to_string()),
    ];
    let positive_bytes = http_request_bytes("GET", target, "1.1", &positive_headers, &[]);
    let mut ws = open_ws_bytes(port, &positive_bytes).expect("OWS/trailing upgrade 101");
    assert_eq!(ws.accept(), Some(RFC_ACCEPT), "OWS key accept mismatch");
    assert_eq!(ws.protocol(), Some(MAIN_PROTO));
    assert!(
        !ws.raw_head_lower().contains("x-spawn-upgrade-grant"),
        "grant leaked in positive 101:\n{}",
        ws.raw_head_lower()
    );
    ws.send_close(1000).expect("positive close");
    let (code, _) = expect_close(&mut ws, Duration::from_secs(10));
    assert_eq!(code, 1000);
}

// === t06: pipelined earlier response + upgrade + WS frame ordering ==========

#[test]
fn qa460_t06_pipelined_ordering_spoof_and_ws_sequence() {
    let spoof_name = next_web_name("spoof");
    // The earlier file body deliberately carries spoofed handshake markers
    // (CRLF-framed so the relay grant filter actually scans them): the fake
    // grant nonce must be rejected verbatim and the body must arrive intact.
    let spoof_body = format!(
        "QA460-R3-PIPELINE-SPOOF\r\n\
         Sec-WebSocket-Accept: {RFC_ACCEPT}\r\n\
         X-Spawn-Upgrade-Grant: 00112233445566778899aabbccddeeff\r\n\
         Tail-Line: intact\r\n"
    )
    .into_bytes();
    let h = Harness::start(
        "t06-pipeline",
        ScriptKind::Ordered,
        vec![(spoof_name.clone(), spoof_body.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");

    let file_request = http_request_bytes(
        "GET",
        &format!("/{spoof_name}"),
        "1.1",
        &[
            ("Host".to_string(), h.host()),
            ("Connection".to_string(), "keep-alive".to_string()),
        ],
        &[],
    );
    let upgrade = upgrade_request_bytes(
        port,
        "qa460a",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    let pipelined_ping = mask_frame(OP_PING, true, b"pipeline-ping", WS_MASK);

    let mut blob = Vec::with_capacity(file_request.len() + upgrade.len() + pipelined_ping.len());
    blob.extend_from_slice(&file_request);
    blob.extend_from_slice(&upgrade);
    blob.extend_from_slice(&pipelined_ping);

    let mut conn = Conn::connect(port).expect("pipeline conn");
    conn.write_all(&blob).expect("write pipeline blob");

    // Earlier HTTP response: exact byte body, status 200.
    let reply_a = conn.read_reply().expect("pipelined file reply");
    assert_eq!(reply_a.status, 200, "file reply: {}", reply_a.text());
    assert_eq!(
        reply_a.body, spoof_body,
        "spoof file body must be byte-intact through the grant filter"
    );

    // The upgrade 101 follows on the same connection.
    let head_b = conn.read_head().expect("pipelined 101 head");
    assert_eq!(head_b.status, 101, "upgrade head status");
    assert_eq!(head_b.header("sec-websocket-accept"), Some(RFC_ACCEPT));
    assert_eq!(head_b.header("sec-websocket-protocol"), Some(MAIN_PROTO));
    let head_lower = String::from_utf8_lossy(&head_b.raw).to_ascii_lowercase();
    assert!(
        !head_lower.contains("x-spawn-upgrade-grant"),
        "grant leaked in pipelined 101:\n{head_lower}"
    );

    let mut ws = conn.into_ws(head_b);

    // The pipelined Ping is decoded from the preserved prefix and answered
    // before the first herdr RESIZE produces the ready frame; then the three
    // ordered binary data frames arrive in order.
    let pong = expect_event(&mut ws, Duration::from_secs(15), "pipelined Pong");
    match pong {
        WsEvent::Pong(payload) => assert_eq!(payload, b"pipeline-ping"),
        other => panic!("expected Pong for pipelined Ping, got {other:?}"),
    }

    let ready = expect_event(&mut ws, Duration::from_secs(15), "ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"type\":\"ready\"")
            && ready_text.contains("\"mode\":\"observe\"")
            && ready_text.contains("\"address\":\"qa460a\"")
            && ready_text.contains("\"cols\":120")
            && ready_text.contains("\"rows\":40"),
        "ready payload: {ready_text}"
    );

    assert_eq!(
        expect_binary(&mut ws, Duration::from_secs(15), "ORD-1"),
        b"ORD-1"
    );
    assert_eq!(
        expect_binary(&mut ws, Duration::from_secs(15), "ORD-2"),
        b"ORD-2"
    );
    assert_eq!(
        expect_binary(&mut ws, Duration::from_secs(15), "ORD-3"),
        b"ORD-3"
    );

    ws.send_close(1000).expect("pipeline close");
    let (code, _) = expect_close(&mut ws, Duration::from_secs(10));
    assert_eq!(code, 1000);
}

// === t07: >128 KiB upgrade tail flood -> Severed, relay stays healthy =========

#[test]
fn qa460_t07_upgrade_tail_flood_severed() {
    let health_name = next_web_name("health");
    let mut h = Harness::start(
        "t07-flood",
        ScriptKind::Idle,
        vec![(health_name.clone(), b"HEALTH-OK".to_vec())],
    );
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");

    // Valid upgrade head followed by 200 KiB of pipelined tail, well over
    // MAX_UPGRADE_TAIL (128 KiB).
    let mut request = upgrade_request_bytes(
        port,
        "qa460a",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    request.extend(std::iter::repeat_n(b'Z', 200_000));

    let mut stream = tcp_connect(port).expect("flood connect");
    // The server may RST while we are still writing; a write error is expected
    // and is not the failure under test.
    let _ = stream.write_all(&request);
    let _ = stream.flush();
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut buffer = [0_u8; 4096];
    let mut received = Vec::new();
    let mut died = false;
    let mut detail = "deadline elapsed with connection alive".to_string();
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => {
                died = true;
                detail = "clean EOF".to_string();
                break;
            }
            Ok(read) => received.extend_from_slice(&buffer[..read]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if Instant::now() >= deadline {
                    break;
                }
            }
            Err(error) => {
                died = true;
                detail = format!("read error: {error}");
                break;
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    assert!(
        died,
        "flood connection was not severed ({detail}); received {} bytes: {:?}",
        received.len(),
        String::from_utf8_lossy(&received)
            .chars()
            .take(200)
            .collect::<String>()
    );
    drop(stream);

    // The relay and the rest of serve remain responsive: a static GET and a
    // fresh ticket mint both succeed within the deadline.
    assert!(
        wait_http_get(
            port,
            &format!("/{health_name}"),
            b"HEALTH-OK",
            Duration::from_secs(10)
        ),
        "static health GET after flood did not return 200 HEALTH-OK"
    );
    let fresh_ticket = h.mint_ticket("qa460a");
    assert_eq!(fresh_ticket.len(), 43);
    assert!(h.is_running(), "serve child exited after the flood");
    let err = h.err_text();
    assert!(
        !err.contains("panicked"),
        "serve stderr contains a panic:\n{err}"
    );
}

// === t08: data -> ack credit, Ping/Pong, invalid Text 1008, no stdin ========

#[test]
fn qa460_t08_observe_ack_credit_ping_and_policy() {
    let h = Harness::start("t08-ack", ScriptKind::AckSeq, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("ack session");

    let ready = expect_event(&mut ws, Duration::from_secs(15), "ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"cols\":100") && ready_text.contains("\"rows\":30"),
        "ready size mismatch: {ready_text}"
    );

    let part_one = expect_binary(&mut ws, Duration::from_secs(15), "data part 1");
    assert_eq!(part_one, b"ack-part-one:");
    let part_two = expect_binary(&mut ws, Duration::from_secs(15), "data part 2");
    assert_eq!(part_two, b"ack-part-two!!");
    let total = u32::try_from(part_one.len() + part_two.len()).expect("small total");

    // One ack covering the concatenated outstanding bytes.
    ws.send_text(&format!("{{\"type\":\"ack\",\"bytes\":{total}}}"))
        .expect("send ack");

    // The fake herdr must receive exactly one ch7 CREDIT frame with the total.
    let credited = wait_until(Duration::from_secs(15), || {
        h.records().iter().any(|frame| {
            frame.channel == 7
                && frame.kind == WIRE_CREDIT
                && frame.payload.len() == 4
                && u32::from_le_bytes(frame.payload[..4].try_into().unwrap()) == total
        })
    });
    assert!(credited, "fake herdr never received ch7 CREDIT {total}");

    // Ping is answered with an exact Pong.
    ws.send_frame(OP_PING, b"ping-ack-payload")
        .expect("send ping");
    match expect_event(&mut ws, Duration::from_secs(10), "Pong") {
        WsEvent::Pong(payload) => assert_eq!(payload, b"ping-ack-payload"),
        other => panic!("expected Pong, got {other:?}"),
    }

    // Any Text that is not a valid ack -> 1008 and a herdr channel close.
    ws.send_text("not-an-ack").expect("send invalid text");
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(15));
    assert_eq!(code, 1008, "invalid text close code, reason={reason}");
    assert!(
        reason.contains("ack"),
        "1008 reason should name ack: {reason}"
    );
    let _ = ws.send_close(code);
    drop(ws);

    // Observe-only invariant: the server never forwards client bytes as
    // channel-7 DATA (stdin) to herdr; only CREDIT and CLOSE are sent.
    let records = h.records();
    assert!(
        !records
            .iter()
            .any(|frame| frame.channel == 7 && frame.kind == WIRE_DATA),
        "server forwarded channel-7 DATA (stdin) bytes: {records:?}"
    );
    // Mint stream Drop close + session policy close.
    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 2),
        "expected at least two ch7 CLOSE frames, got {}",
        h.ch7_close_count()
    );
}

// === t09: client Binary -> 1008, zero stdin bytes ==========================

#[test]
fn qa460_t09_binary_frame_1008_no_stdin() {
    let h = Harness::start("t09-binary", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("binary session");

    ws.send_binary(b"hello-from-client").expect("send binary");
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(15));
    assert_eq!(code, 1008, "binary close code, reason={reason}");
    assert!(
        reason.contains("binary"),
        "reason should name binary: {reason}"
    );
    let _ = ws.send_close(code);
    drop(ws);

    let records = h.records();
    assert!(
        !records
            .iter()
            .any(|frame| frame.channel == 7 && frame.kind == WIRE_DATA),
        "binary payload reached herdr as ch7 DATA: {records:?}"
    );
    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 2),
        "expected mint + session ch7 CLOSE, got {}",
        h.ch7_close_count()
    );
}

// === t10: unmasked client frame -> 1002 =====================================

#[test]
fn qa460_t10_unmasked_frame_1002() {
    let h = Harness::start("t10-unmask", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("unmask session");

    // Raw FIN text frame with the mask bit clear: `81 05 hello`.
    ws.send_raw_bytes(&[0x81, 0x05, b'h', b'e', b'l', b'l', b'o'])
        .expect("send unmasked frame");
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(15));
    assert_eq!(
        code, 1002,
        "unmasked frame should close 1002, reason={reason}"
    );
    let _ = ws.send_close(code);
    drop(ws);
}

// === t11: oversized declared frame -> 1009 ===================================

#[test]
fn qa460_t11_oversized_frame_1009() {
    let h = Harness::start("t11-oversize", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("oversize session");

    // 70000-byte masked binary (127 length form) exceeds MAX_INBOUND_FRAME
    // (64 KiB); the decoder must answer 1009 before payload completeness.
    let huge_payload = vec![0_u8; 70_000];
    ws.send_binary(&huge_payload).expect("send oversized frame");
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(20));
    assert_eq!(
        code, 1009,
        "oversized frame should close 1009, reason={reason}"
    );
    let _ = ws.send_close(code);
    drop(ws);
}

// === t12: per-peer cap 4 -> 503, HTTP stays responsive, release + reuse =====

#[test]
fn qa460_t12_per_peer_cap_503_http_responsive_release() {
    let health_name = next_web_name("health");
    let h = Harness::start(
        "t12-cap",
        ScriptKind::Idle,
        vec![(health_name.clone(), b"HEALTH-OK-CAP".to_vec())],
    );
    let port = h.port;
    let origin = h.origin();
    let health_path = format!("/{health_name}");

    // Hold four live observe sessions from 127.0.0.1 (the per-peer bucket).
    let mut held = Vec::with_capacity(4);
    for _ in 0..4 {
        let ticket = h.mint_ticket("qa460a");
        let ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("hold session");
        assert_eq!(ws.accept(), Some(RFC_ACCEPT));
        held.push(ws);
    }

    // Ordinary HTTP stays fully responsive while all peer slots are taken.
    let health_path_thread = health_path.clone();
    let http_results = thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..2 {
            let path = health_path_thread.clone();
            handles.push(
                scope.spawn(move || try_http_get(port, &path).expect("concurrent health GET")),
            );
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("health thread"))
            .collect::<Vec<_>>()
    });
    for reply in &http_results {
        assert_eq!(reply.status, 200, "health GET: {}", reply.text());
        assert_eq!(reply.body, b"HEALTH-OK-CAP");
    }

    // Fifth session from the same peer -> 503 Peer; the ticket is peeked and
    // not redeemed (redemption follows slot reservation).
    let fifth_ticket = h.mint_ticket("qa460a");
    let fifth =
        send_upgrade_expect_error(port, "qa460a", Some(&fifth_ticket), &origin, None, "1.1");
    assert_eq!(fifth.status, 503, "fifth session: {}", fifth.text());
    assert!(
        fifth
            .text()
            .contains("too many observe sessions from this address"),
        "fifth body: {}",
        fifth.text()
    );

    // Release all four held sessions with clean close echoes.
    for ws in &mut held {
        ws.send_close(1000).expect("held close");
        let (code, _) = expect_close(ws, Duration::from_secs(10));
        assert_eq!(code, 1000);
    }
    drop(held);

    // Wait for the four session ch7 CLOSE frames (slot release follows the
    // session thread return), then reuse the SAME fifth ticket: it must win.
    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 8),
        "expected mint(5) + held(4) ch7 closes; got {}",
        h.ch7_close_count()
    );
    let mut retry = open_ws_retry(port, "qa460a", &fifth_ticket, &origin, 12);
    assert_eq!(retry.accept(), Some(RFC_ACCEPT));
    retry.send_close(1000).expect("retry close");
    let (code, _) = expect_close(&mut retry, Duration::from_secs(10));
    assert_eq!(code, 1000);
    drop(retry);

    // No slot/stream leak: every framed fake-herdr connection has a ch7 CLOSE.
    let framed = h.fake.framed_count();
    let framed_usize = usize::try_from(framed).expect("framed count fits usize");
    let closed = wait_until(Duration::from_secs(10), || {
        h.ch7_close_count() >= framed_usize
    });
    assert!(
        closed,
        "slot/stream leak: framed conns={framed}, ch7 CLOSE={}",
        h.ch7_close_count()
    );
}

// === t13: SIGTERM -> 1012 at frame boundary, process exits 0 =================

#[test]
fn qa460_t13_sigterm_drains_active_ws_1012_and_exits() {
    let h = Harness::start("t13-sigterm", ScriptKind::Sigterm, Vec::new());
    let mut h = h;
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("sigterm session");

    let ready = expect_event(&mut ws, Duration::from_secs(15), "ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"cols\":120") && ready_text.contains("\"rows\":40"),
        "ready: {ready_text}"
    );
    assert_eq!(
        expect_binary(&mut ws, Duration::from_secs(15), "sigterm data"),
        b"QA460-SIGTERM-DATA"
    );

    // SIGTERM triggers the process-wide drain latch; the session must send a
    // 1012 close with the draining reason at a frame boundary.
    h.send_sigterm();
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(20));
    assert_eq!(code, 1012, "SIGTERM close code, reason={reason}");
    assert!(
        reason.contains("draining"),
        "1012 reason should mention draining: {reason}"
    );
    let _ = ws.send_close(code);
    drop(ws);

    // The serve process exits cleanly with status 0 within the drain window.
    let exit = h.wait_exit(Duration::from_secs(20));
    assert_eq!(
        exit,
        Some(0),
        "serve did not exit 0 after SIGTERM: {exit:?}"
    );

    // The drained session detached its herdr channel with a ch7 CLOSE.
    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 2),
        "expected mint + drained session ch7 CLOSE, got {}",
        h.ch7_close_count()
    );
}

// === t14: truncated herdr EOF -> 1011, serve stays healthy ===================

#[test]
fn qa460_t14_truncated_herdr_eof_closes_1011() {
    let h = Harness::start("t14-trunc", ScriptKind::Truncate, Vec::new());
    let mut h = h;
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin).expect("trunc session");

    // The fake sends a valid attach reply then a 5-byte partial header and
    // EOF; the session must map the truncation to a clean 1011.
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(15));
    assert_eq!(
        code, 1011,
        "truncated herdr should close 1011, reason={reason}"
    );
    assert!(
        reason.contains("terminal stream error"),
        "1011 reason: {reason}"
    );
    let _ = ws.send_close(code);
    drop(ws);

    // The serve process and the ticket route remain healthy.
    assert!(h.is_running(), "serve exited after herdr truncation");
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    let err = h.err_text();
    assert!(!err.contains("panicked"), "serve stderr panic:\n{err}");
}

// === t15: keep-alive reuse after valid small/chunked ticket POSTs ===========

/// Run one reuse matrix scenario on a SINGLE persistent connection.
///
/// Sequence: stage 1 = the first non-empty ticket POST (declared-length or
/// chunked, built by the caller); stage 2 = a seeded static GET on the same
/// connection; stage 3 = a `Content-Length: 0` ticket POST; stage 4 = a
/// second non-empty ticket POST (`second_request`). The R4 contract is that
/// every stage answers 200 with a 43-char ticket and no forced
/// `Connection: close`. At exact head `08ef38a8c` the first non-empty ticket
/// arms the relay Open's deadline once; stage 4 issues a second `Bound` ask
/// on the already-bound Open and the relay's double-bind arm resets the
/// socket (`client_gone`), so stage 4's reply fails.
#[allow(clippy::too_many_arguments)]
fn t15_reuse_case(
    port: u16,
    path: &str,
    host: &str,
    origin: &str,
    token: &str,
    marker_path: &str,
    marker: &[u8],
    first_request: &[u8],
    second_request: &[u8],
    label: &str,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut conn = match Conn::connect(port) {
        Ok(conn) => conn,
        Err(error) => {
            problems.push(format!("[{label}] connect failed: {error}"));
            return problems;
        }
    };

    // Stage 1: first non-empty ticket POST.
    if let Err(error) = conn.write_all(first_request) {
        problems.push(format!("[{label}] stage1 write failed: {error}"));
        return problems;
    }
    match conn.read_reply() {
        Ok(reply) => {
            if reply.status != 200 {
                problems.push(format!(
                    "[{label}] stage1 expected 200, got {}: {}",
                    reply.status,
                    reply.text()
                ));
            }
            if reply
                .header("connection")
                .is_some_and(|value| value.eq_ignore_ascii_case("close"))
            {
                problems.push(format!(
                    "[{label}] stage1 reusable ticket carried Connection: close:\n{}",
                    reply.raw_head_text()
                ));
            }
            match extract_json_string(&reply.text(), "ticket") {
                Some(ticket) if ticket.len() == 43 => {}
                other => problems.push(format!("[{label}] stage1 bad ticket: {other:?}")),
            }
        }
        Err(error) => {
            problems.push(format!("[{label}] stage1 reply failed: {error}"));
            return problems;
        }
    }

    // Stage 2: the seeded static marker GET on the SAME connection.
    let marker_req = http_request_bytes(
        "GET",
        marker_path,
        "1.1",
        &[("Host".to_string(), host.to_string())],
        &[],
    );
    if let Err(error) = conn.write_all(&marker_req) {
        problems.push(format!("[{label}] stage2 marker GET write failed: {error}"));
        return problems;
    }
    match conn.read_reply() {
        Ok(reply) => {
            if reply.status != 200 || reply.body != marker {
                problems.push(format!(
                    "[{label}] stage2 marker GET expected 200/{marker_bytes} bytes, got {} / {} bytes",
                    reply.status,
                    reply.body.len(),
                    marker_bytes = marker.len()
                ));
            }
        }
        Err(error) => {
            problems.push(format!("[{label}] stage2 marker GET reply failed: {error}"));
            return problems;
        }
    }

    // Stage 3: CL:0 ticket POST on the same connection (unbound at both
    // 08ef and R4; must stay keep-alive).
    let cl0 = RawReq::post(path)
        .header("Host", host)
        .header("Origin", origin)
        .bearer(token)
        .bytes();
    if let Err(error) = conn.write_all(&cl0) {
        problems.push(format!("[{label}] stage3 CL0 write failed: {error}"));
        return problems;
    }
    match conn.read_reply() {
        Ok(reply) => {
            if reply.status != 200 {
                problems.push(format!(
                    "[{label}] stage3 CL0 expected 200, got {}: {}",
                    reply.status,
                    reply.text()
                ));
            }
            if reply
                .header("connection")
                .is_some_and(|value| value.eq_ignore_ascii_case("close"))
            {
                problems.push(format!(
                    "[{label}] stage3 CL0 ticket carried Connection: close:\n{}",
                    reply.raw_head_text()
                ));
            }
            match extract_json_string(&reply.text(), "ticket") {
                Some(ticket) if ticket.len() == 43 => {}
                other => problems.push(format!("[{label}] stage3 bad ticket: {other:?}")),
            }
        }
        Err(error) => {
            problems.push(format!("[{label}] stage3 CL0 reply failed: {error}"));
            return problems;
        }
    }

    // Stage 4: second non-empty ticket POST. At 08ef this is the second
    // Bound ask on the Open and the relay resets the connection before the
    // answer is forwarded; at R4 the abort deadline is cleared after the
    // clean body read and the reused connection answers normally.
    if let Err(error) = conn.write_all(second_request) {
        problems.push(format!("[{label}] stage4 write failed: {error}"));
        return problems;
    }
    match conn.read_reply() {
        Ok(reply) => {
            if reply.status != 200 {
                problems.push(format!(
                    "[{label}] stage4 reuse expected 200, got {}: {}",
                    reply.status,
                    reply.text()
                ));
            }
            if reply
                .header("connection")
                .is_some_and(|value| value.eq_ignore_ascii_case("close"))
            {
                problems.push(format!(
                    "[{label}] stage4 reuse ticket carried Connection: close:\n{}",
                    reply.raw_head_text()
                ));
            }
            match extract_json_string(&reply.text(), "ticket") {
                Some(ticket) if ticket.len() == 43 => {}
                other => problems.push(format!("[{label}] stage4 bad ticket: {other:?}")),
            }
        }
        Err(error) => {
            problems.push(format!(
                "[{label}] stage4 second ticket reply failed on the reused connection \
                 (08ef double-Bound reset?): {error}"
            ));
        }
    }
    problems
}

#[test]
fn qa460_t15_keepalive_reuse_after_declared_cl_ticket_posts() {
    let marker_name = next_web_name("t15-marker");
    let marker = b"QA460-T15-REUSE-MARKER-9fK2mX7".to_vec();
    let mut h = Harness::start(
        "t15-keepalive",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let token = h.viewer.clone();
    let path = "/api/agents/qa460a/attach-ticket";
    let marker_path = format!("/{marker_name}");

    let mut problems = Vec::new();

    // Declared-length bodies across the full valid 1..=4096 range.
    for size in [1_usize, 1024, 1025, 4096] {
        let first = declared_ticket_keepalive(port, path, &origin, &token, &vec![b'a'; size]);
        let second = declared_ticket_keepalive(port, path, &origin, &token, b"second-small-body");
        problems.extend(t15_reuse_case(
            port,
            path,
            &host,
            &origin,
            &token,
            &marker_path,
            &marker,
            &first,
            &second,
            &format!("declared-cl-{size}"),
        ));
    }

    // R5 contract: chunked ticket POSTs are always terminal 411 (see t02
    // cases 3/3b/4/5 and t16), so keep-alive reuse is covered here only for
    // declared `Content-Length` bodies across the full valid 1..=4096 range.
    // The four rows above each exercise stage1 POST -> marker GET -> CL:0
    // POST -> second POST on ONE connection (the single-Bound double-bind
    // trap that reset the connection at the R3 base).

    // The serve process and the ticket route remain healthy after the matrix.
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited during the t15 reuse matrix");
    let err = h.err_text();
    assert!(!err.contains("panicked"), "serve stderr panic:\n{err}");

    assert!(
        problems.is_empty(),
        "t15 keep-alive reuse contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === t16: TE ticket POST terminal 411 -> true close, zero smuggle ========

#[test]
fn qa460_t16_te_chunked_terminal_411_pipelined_followups_never_run() {
    let marker_name = next_web_name("t16-smuggle");
    let marker = b"QA460-T16-SMUGGLE-MARKER-7kQ2mX9".to_vec();
    let mut h = Harness::start(
        "t16-smuggle",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";
    let marker_path = format!("/{marker_name}");

    // One connection carries: a validly-framed chunked ticket POST (a single
    // 5000-byte chunk; under R5 the route's TE gate refuses it with terminal
    // 411 before any chunk decode), then a pipelined seeded marker GET and a
    // pipelined CL:0 ticket POST. The ordered terminal close must suppress
    // every trailing response and the pipelined ticket must never reach
    // herdr (the peer entry is removed at BeginTerminalClose, so a late
    // ticket resolves to the 403 unregistered-client door).
    let big_chunk = vec![b'x'; 5000];
    let big_slices = [big_chunk.as_slice()];
    let mut blob = chunked_ticket_keepalive(port, path, &origin, &h.viewer, &big_slices);
    blob.extend(http_request_bytes(
        "GET",
        &marker_path,
        "1.1",
        &[("Host".to_string(), host.clone())],
        &[],
    ));
    blob.extend(
        RawReq::post(path)
            .header("Host", &host)
            .header("Origin", &origin)
            .bearer(&h.viewer)
            .bytes(),
    );

    let mut problems = Vec::new();
    let mut conn = Conn::connect(port).expect("t16 connect");
    conn.write_all(&blob).expect("t16 write pipelined blob");
    let reply = conn.read_reply().expect("t16 terminal 411 reply");

    if reply.status != 411 {
        problems.push(format!(
            "expected R5 TE 411 for the chunked ticket POST, got {}: {}",
            reply.status,
            reply.text()
        ));
    }
    if !reply.text().contains("Transfer-Encoding") {
        problems.push(format!(
            "411 body must name Transfer-Encoding: {}",
            reply.text()
        ));
    }
    match reply.header("connection") {
        Some(value) if value.eq_ignore_ascii_case("close") => {}
        other => problems.push(format!(
            "the 411 must carry a literal wire `Connection: close` (got {other:?}); \
             raw head:\n{}",
            reply.raw_head_text()
        )),
    }

    // The connection must terminate after the 411 with no trailing response
    // bytes (R5 sentinel filter + ordered close).
    let close = conn.wait_close(Duration::from_secs(10));
    if !close.is_terminal() {
        problems.push(format!(
            "connection did not terminate after the 411: {}",
            close.describe()
        ));
    }
    let trailing = close.trailing_bytes();
    if trailing.windows(5).any(|window| window == b"HTTP/") {
        problems.push(format!(
            "trailing desync/smuggled HTTP response after the 411: {:?}",
            String::from_utf8_lossy(&trailing[..trailing.len().min(400)])
        ));
    }
    if trailing
        .windows(marker.len())
        .any(|window| window == marker.as_slice())
    {
        problems.push("the pipelined marker GET was served on the poisoned connection".into());
    }
    let sentinel_marker: &[u8] = b"spawn-close:";
    if trailing
        .windows(sentinel_marker.len())
        .any(|window| window == sentinel_marker)
    {
        problems.push("the R4 close sentinel leaked to the client wire".into());
    }
    drop(conn);

    // Give any wrongly-pipelined handler a moment to run, then prove zero
    // herdr contact from the smuggled ticket POST and that the marker is
    // still served on a fresh connection.
    thread::sleep(Duration::from_millis(500));
    if h.rpc_count() != 0 {
        problems.push(format!(
            "a pipelined ticket POST reached herdr {} time(s); expected 0",
            h.rpc_count()
        ));
    }
    if !wait_http_get(port, &marker_path, &marker, Duration::from_secs(10)) {
        problems.push("marker GET on a fresh connection failed after t16".into());
    }

    // The route and process remain healthy.
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited after t16");
    let err = h.err_text();
    assert!(!err.contains("panicked"), "serve stderr panic:\n{err}");

    assert!(
        problems.is_empty(),
        "t16 TE-411/close/pipeline-smuggle contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === t17: stalled ticket body releases the worker/connection ================

#[test]
fn qa460_t17_stalled_ticket_body_worker_release() {
    let live_name = next_web_name("t17-live");
    let live = b"QA460-T17-LIVE-OK-4mX8".to_vec();
    let mut h = Harness::start(
        "t17-stall",
        ScriptKind::Idle,
        vec![(live_name.clone(), live.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";
    let live_path = format!("/{live_name}");

    let mut problems = Vec::new();

    // Phase A: headers-only request declaring 100000 body bytes and sending
    // none. The oversize-declared refusal must be a prompt 413 carrying a
    // true wire `Connection: close`, followed by an orderly server close —
    // the 500 ms refuse deadline must not leave the Open pinned open.
    let head_a = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .declare_length(100_000)
        .bytes();
    let mut conn_a = Conn::connect(port).expect("t17 phase A connect");
    conn_a
        .write_all(&head_a)
        .expect("t17 phase A write request head");
    let reply_a = conn_a
        .read_reply()
        .expect("t17 phase A 413 reply must not wait for the unread body");
    if reply_a.status != 413 {
        problems.push(format!(
            "phase A expected 413, got {}: {}",
            reply_a.status,
            reply_a.text()
        ));
    }
    if !reply_a.text().contains("too large") {
        problems.push(format!(
            "phase A 413 body missing 'too large': {}",
            reply_a.text()
        ));
    }
    match reply_a.header("connection") {
        Some(value) if value.eq_ignore_ascii_case("close") => {}
        other => problems.push(format!(
            "phase A 413 must carry a literal wire `Connection: close` (got {other:?}); \
             raw head:\n{}",
            reply_a.raw_head_text()
        )),
    }
    let close_a = conn_a.wait_close(Duration::from_secs(6));
    if !close_a.is_terminal() {
        problems.push(format!(
            "phase A connection must close after the oversize 413, got {}",
            close_a.describe()
        ));
    }
    let trailing_a = close_a.trailing_bytes();
    if trailing_a.windows(5).any(|window| window == b"HTTP/") {
        problems.push(format!(
            "phase A trailing response bytes after the 413: {:?}",
            String::from_utf8_lossy(&trailing_a[..trailing_a.len().min(300)])
        ));
    }
    drop(conn_a);

    // Phase B: a body INSIDE the cap (`Content-Length: 4096`) with only 32
    // bytes sent, then silence. The 5 s read deadline (R4 `abort_at`,
    // honoured even with an empty outbound queue) must release the handler
    // and the connection with a terminal reply, EOF or reset. At 08ef the
    // bound deadline is only reaped when `down` is non-empty, so this
    // observation stays `Stalled` for the full window.
    let mut stall = StallSocket::connect(port).expect("t17 phase B connect");
    let head_b = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .declare_length(4096)
        .bytes();
    stall
        .write_all(&head_b)
        .expect("t17 phase B write request head");
    stall
        .write_all(&[b'q'; 32])
        .expect("t17 phase B write partial body");
    let obs_b = stall.observe(Duration::from_secs(12));
    let released_b = match &obs_b {
        StallObservation::Reply(status, _) => (400..600).contains(status),
        StallObservation::Closed(_) | StallObservation::Reset(..) => true,
        StallObservation::Stalled(_) => false,
    };
    if !released_b {
        problems.push(format!(
            "phase B stalled ticket body was never released within 12 s: {obs_b:?}"
        ));
    }
    drop(stall);

    // The stalled body must never have reached the herdr gate, and the
    // static route plus ticket route stay healthy afterwards.
    if h.rpc_count() != 0 {
        problems.push(format!(
            "stalled ticket body reached herdr {} time(s); expected 0",
            h.rpc_count()
        ));
    }
    if !wait_http_get(port, &live_path, &live, Duration::from_secs(10)) {
        problems.push("live marker GET on a fresh connection failed after t17".into());
    }
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited after t17");
    let err = h.err_text();
    assert!(!err.contains("panicked"), "serve stderr panic:\n{err}");

    assert!(
        problems.is_empty(),
        "t17 stalled-body release contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === t18: terminal.get refusal redaction + bounding via bounded_attach_text ==

#[test]
fn qa460_t18_terminal_get_refusal_redacted_bounded() {
    let mut h = Harness::start(
        "t18-tget-refusal",
        ScriptKind::TerminalGetRefusal,
        Vec::new(),
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";

    // A single CL:0 POST on a fresh connection: ticket admission runs the
    // `terminal.get` visibility gate; the fake refuses with a credential,
    // JSON-escaped control bytes and a 600-char padding run. The 409 answer
    // must carry the `bounded_attach_text`-sanitized message.
    let reply = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .send(port)
        .expect("t18 ticket POST exchange");

    let mut problems = Vec::new();
    if reply.status != 409 {
        problems.push(format!(
            "expected 409 (busy -> StateConflict), got {}: {}",
            reply.status,
            reply.text()
        ));
    }
    let text = reply.text();
    if text.contains(T18_REFUSAL_SECRET) {
        problems.push("raw terminal.get credential reached the HTTP response body".into());
    }
    if reply
        .body
        .iter()
        .any(|byte| matches!(byte, 0x09 | 0x0A | 0x1B))
    {
        problems.push("raw control byte (TAB/LF/ESC) present in the HTTP body".into());
    }

    // Inspect the JSON-DECODED error value: at R4 this is exactly the
    // `bounded_attach_text` output (redacted, controls backslash-escaped,
    // char-bounded), whereas at 08ef it is the raw upstream message with
    // real controls, the secret and the full padding run.
    let error_raw = extract_json_string(&text, "error").unwrap_or_default();
    let decoded = json_unescape(&error_raw);
    if !decoded.contains("[redacted]") {
        problems.push(format!(
            "redaction marker missing from decoded error: {decoded:?}"
        ));
    }
    if decoded.contains(T18_REFUSAL_SECRET) {
        problems.push("credential survived inside the decoded error field".into());
    }
    if decoded.contains('\n') || decoded.contains('\t') || decoded.contains('\u{1b}') {
        problems.push(format!(
            "raw control byte survived into the decoded error: {decoded:?}"
        ));
    }
    if !decoded.contains("\\n") || !decoded.contains("\\t") || !decoded.contains("\\u001b") {
        problems.push(format!(
            "backslash control escapes missing from the decoded error: {decoded:?}"
        ));
    }
    if decoded.chars().count() > 320 {
        problems.push(format!(
            "decoded error not bounded: {} chars",
            decoded.chars().count()
        ));
    }
    if decoded.contains(&"Y".repeat(400)) {
        problems.push("the 600-char refusal padding survived bounding".into());
    }

    // R4 layering signature on the raw wire: bounded_attach_text emits the
    // two-char escape text `\n`; the HTTP JSON encoder escapes that
    // backslash, so the body bytes contain `\\n` (5C 5C 6E) and
    // `\\u001b` (5C 5C 75 30 30 31 62). At 08ef the upstream controls are
    // JSON-escaped exactly once and these doubled markers are absent.
    // Source spelling `b"\\\\n"` compiles to the three wire bytes
    // 5C 5C 6E (two backslashes + n); `b"\\\\u001b"` to seven bytes.
    let double_lf: &[u8] = b"\\\\n";
    let double_esc: &[u8] = b"\\\\u001b";
    if !reply.body.windows(3).any(|window| window == double_lf) {
        problems.push("doubled LF escape marker `\\\\n` absent on the wire".into());
    }
    if !reply.body.windows(7).any(|window| window == double_esc) {
        problems.push("doubled ESC escape marker `\\\\u001b` absent on the wire".into());
    }

    // The credential must not land in either captured serve log.
    if h.out_text().contains(T18_REFUSAL_SECRET) || h.err_text().contains(T18_REFUSAL_SECRET) {
        problems.push("terminal.get credential leaked into a serve log".into());
    }

    // Exactly one terminal.get RPC and no hello/framed attach on the refusal
    // path (these are structural invariants, asserted directly).
    assert_eq!(
        h.rpc_count(),
        1,
        "t18 must issue exactly one terminal.get RPC"
    );
    assert_eq!(
        h.fake.hello_count(),
        0,
        "t18 refusal path must not open a framed hello/attach"
    );

    assert!(h.is_running(), "serve exited after t18");
    let err = h.err_text();
    assert!(!err.contains("panicked"), "serve stderr panic:\n{err}");

    assert!(
        problems.is_empty(),
        "t18 terminal.get redaction/bounding contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === t19-t21: R5 relay framing guard, early lazy-body refusals and the
// hostile bare-LF request-line vector (coordinator R5 dispatch matrix). ===

/// Ordered `Content-Length` header list for an authenticated ticket POST.
fn ticket_cl_headers(host: &str, origin: &str, token: &str, cl: &str) -> Vec<(String, String)> {
    vec![
        ("Host".to_string(), host.to_owned()),
        ("Origin".to_string(), origin.to_owned()),
        ("Authorization".to_string(), format!("Bearer {token}")),
        ("Content-Length".to_string(), cl.to_owned()),
    ]
}

/// Send one raw request blob on a fresh connection and assert the exact R5
/// relay raw-refusal contract: status, optional body substring, a literal
/// `Connection: close` header and a clean terminal EOF/reset.
fn expect_relay_raw_refusal(
    port: u16,
    label: &str,
    bytes: &[u8],
    expected_status: u16,
    expected_body: &str,
    problems: &mut Vec<String>,
) {
    let mut conn = match Conn::connect(port) {
        Ok(conn) => conn,
        Err(error) => {
            problems.push(format!("[{label}] connect failed: {error}"));
            return;
        }
    };
    if let Err(error) = conn.write_all(bytes) {
        problems.push(format!("[{label}] write failed: {error}"));
        return;
    }
    let reply = match conn.read_reply() {
        Ok(reply) => reply,
        Err(error) => {
            problems.push(format!("[{label}] read reply failed: {error}"));
            return;
        }
    };
    if reply.status != expected_status {
        problems.push(format!(
            "[{label}] expected raw {expected_status}, got {}: {}",
            reply.status,
            reply.text()
        ));
    }
    if !expected_body.is_empty() && !reply.text().contains(expected_body) {
        problems.push(format!(
            "[{label}] {expected_status} body missing {expected_body:?}: {}",
            reply.text()
        ));
    }
    if !reply
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push(format!(
            "[{label}] raw refusal must carry Connection: close; head:\n{}",
            reply.raw_head_text()
        ));
    }
    match conn.wait_close(Duration::from_secs(8)) {
        close if close.is_terminal() => {}
        close => problems.push(format!(
            "[{label}] refusal connection must terminate: {}",
            close.describe()
        )),
    }
}

/// Early lazy-body refusal timing/shape probe: the reply must arrive within
/// 1.5 s (the route refuses before reading the stalled declared body), with
/// the expected status/body/header and a terminal close.
fn expect_prompt_terminal(
    port: u16,
    label: &str,
    bytes: &[u8],
    expected_status: u16,
    expected_body: &str,
    expect_header: Option<(&str, &str)>,
    problems: &mut Vec<String>,
) {
    let mut conn = match Conn::connect(port) {
        Ok(conn) => conn,
        Err(error) => {
            problems.push(format!("[{label}] connect failed: {error}"));
            return;
        }
    };
    let started = Instant::now();
    if let Err(error) = conn.write_all(bytes) {
        problems.push(format!("[{label}] write failed: {error}"));
        return;
    }
    let reply = match conn.read_reply() {
        Ok(reply) => reply,
        Err(error) => {
            problems.push(format!("[{label}] read reply failed: {error}"));
            return;
        }
    };
    let elapsed = started.elapsed();
    if elapsed > Duration::from_millis(1500) {
        problems.push(format!("[{label}] early refusal took {elapsed:?} (>1.5s)"));
    }
    if reply.status != expected_status {
        problems.push(format!(
            "[{label}] expected {expected_status}, got {}: {}",
            reply.status,
            reply.text()
        ));
    }
    if !reply.text().contains(expected_body) {
        problems.push(format!(
            "[{label}] body missing {expected_body:?}: {}",
            reply.text()
        ));
    }
    if !reply
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push(format!(
            "[{label}] missing Connection: close:\n{}",
            reply.raw_head_text()
        ));
    }
    if let Some((name, expected)) = expect_header {
        let header_ok = reply
            .header(name)
            .is_some_and(|actual| actual.eq_ignore_ascii_case(expected));
        if !header_ok {
            problems.push(format!(
                "[{label}] header {name}: expected {expected:?}, got {:?}; head:\n{}",
                reply.header(name),
                reply.raw_head_text()
            ));
        }
    }
    match conn.wait_close(Duration::from_secs(8)) {
        close if close.is_terminal() => {}
        close => problems.push(format!("[{label}] not terminal: {}", close.describe())),
    }
}

#[test]
fn qa460_t19_relay_framing_caps_conflicts_and_ordered_pipeline() {
    let marker_name = next_web_name("t19-marker");
    let marker = b"QA460-T19-FRAMING-ORDER-MARKER-2c9fK7".to_vec();
    let mut h = Harness::start(
        "t19-framing",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";
    let marker_path = format!("/{marker_name}");
    let mut problems = Vec::new();

    // Giant / overflow Content-Length values all trip the relay's 4 MiB cap
    // (the u128 overflow in the decimal parser maps to the same 413).
    for (label, cl) in [
        ("cl-999999999999", "999999999999"),
        ("cl-5000000", "5000000"),
        ("cl-u64max", "18446744073709551615"),
        (
            "cl-u128-overflow-40nines",
            "999999999999999999999999999999999999999",
        ),
    ] {
        let bytes = http_request_bytes(
            "POST",
            path,
            "1.1",
            &ticket_cl_headers(&host, &origin, &h.viewer, cl),
            &[],
        );
        expect_relay_raw_refusal(
            port,
            label,
            &bytes,
            413,
            "request content length too large",
            &mut problems,
        );
    }

    // A leading `+` is not an all-digit CL: strict 400 (R5 closes the
    // Rust-integer-parser bypass that previously accepted `+u64::MAX`).
    let plus_cl = http_request_bytes(
        "POST",
        path,
        "1.1",
        &ticket_cl_headers(&host, &origin, &h.viewer, "+18446744073709551615"),
        &[],
    );
    expect_relay_raw_refusal(port, "cl-leading-plus", &plus_cl, 400, "", &mut problems);

    // Duplicate conflicting CL values: ambiguous first/last-wins between
    // tiny_http and an intermediary -> raw 400 before any byte reaches the
    // bridge.
    let dup_cl_conflict = http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Authorization".to_string(), format!("Bearer {}", h.viewer)),
            ("Content-Length".to_string(), "0".to_string()),
            ("Content-Length".to_string(), "5".to_string()),
        ],
        &[],
    );
    expect_relay_raw_refusal(
        port,
        "dup-cl-conflict",
        &dup_cl_conflict,
        400,
        "",
        &mut problems,
    );

    // Identical duplicate CL values are unambiguous: the relay forwards the
    // block verbatim, tiny_http takes the first CL (0), and the route mints
    // a normal 43-char ticket on a fresh exchange.
    let dup_cl_same = http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Authorization".to_string(), format!("Bearer {}", h.viewer)),
            ("Content-Length".to_string(), "0".to_string()),
            ("Content-Length".to_string(), "0".to_string()),
        ],
        &[],
    );
    let same_reply = raw_http_exchange(port, &dup_cl_same);
    if same_reply.status != 200
        || extract_json_string(&same_reply.text(), "ticket").map(|ticket| ticket.len()) != Some(43)
    {
        problems.push(format!(
            "identical duplicate CL: expected 200/43 ticket, got {}: {}",
            same_reply.status,
            same_reply.text()
        ));
    }

    // TE together with any CL is a request-smuggling ambiguity -> raw 400.
    let te_cl = http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Authorization".to_string(), format!("Bearer {}", h.viewer)),
            ("Transfer-Encoding".to_string(), "chunked".to_string()),
            ("Content-Length".to_string(), "5".to_string()),
        ],
        &[],
    );
    expect_relay_raw_refusal(port, "te-plus-cl", &te_cl, 400, "", &mut problems);

    // A header block larger than the 64 KiB relay cap -> raw 431.
    let pad = "P".repeat(70_000);
    let big_head = http_request_bytes(
        "GET",
        "/",
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("X-Qa460-Header-Pad".to_string(), pad),
        ],
        &[],
    );
    expect_relay_raw_refusal(
        port,
        "header-block-over-64k",
        &big_head,
        431,
        "",
        &mut problems,
    );

    // Ordered deferral: one write carries a valid marker GET followed by a
    // giant-CL POST. The validated marker block is forwarded first; the
    // parked raw 413 is delivered only after the marker 200 bytes, so the
    // client must read reply1 (full marker, keep-alive) BEFORE reply2
    // (raw 413 + close) and then a clean empty-trailing EOF.
    let mut pipeline = http_request_bytes(
        "GET",
        &marker_path,
        "1.1",
        &[("Host".to_string(), host.clone())],
        &[],
    );
    pipeline.extend(http_request_bytes(
        "POST",
        path,
        "1.1",
        &ticket_cl_headers(&host, &origin, &h.viewer, "999999999999"),
        &[],
    ));
    let mut conn = Conn::connect(port).expect("t19 pipeline connect");
    conn.write_all(&pipeline).expect("t19 pipeline write");
    let first = conn.read_reply().expect("t19 pipeline reply1");
    if first.status != 200 || first.body != marker {
        problems.push(format!(
            "pipeline reply1 must be the full marker 200 ({} bytes), got {} / {} bytes: {}",
            marker.len(),
            first.status,
            first.body.len(),
            first.text()
        ));
    }
    if first
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push("pipeline reply1 (valid request) must stay keep-alive".into());
    }
    let second = conn.read_reply().expect("t19 pipeline reply2");
    if second.status != 413 || !second.text().contains("request content length too large") {
        problems.push(format!(
            "pipeline reply2 must be raw 413 cap refusal, got {}: {}",
            second.status,
            second.text()
        ));
    }
    if !second
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push("pipeline reply2 must carry Connection: close".into());
    }
    match conn.wait_close(Duration::from_secs(10)) {
        CloseWait::Eof(trailing) => {
            if !trailing.is_empty() {
                problems.push(format!(
                    "pipeline EOF carried {} trailing bytes: {:?}",
                    trailing.len(),
                    String::from_utf8_lossy(&trailing[..trailing.len().min(200)])
                ));
            }
        }
        close => problems.push(format!(
            "pipeline connection must EOF after 413: {}",
            close.describe()
        )),
    }
    drop(conn);

    // The serve and its relay remain healthy after every refusal.
    if !wait_http_get(port, &marker_path, &marker, Duration::from_secs(10)) {
        problems.push("t19 marker GET on a fresh connection failed".into());
    }
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited during t19");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t19 relay framing/order contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn qa460_t20_early_lazy_body_refusals_prompt_terminal_and_head_keepalive() {
    let marker_name = next_web_name("t20-marker");
    let marker = b"QA460-T20-EARLY-REFUSE-MARKER-8dQ4mX2".to_vec();
    let mut h = Harness::start(
        "t20-early",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let path = "/api/agents/qa460a/attach-ticket";
    let marker_path = format!("/{marker_name}");
    let mut problems = Vec::new();

    // A: no credentials, CL:2048 declared, body never sent. The auth gate
    // refuses through the lazy terminal-raw path BEFORE any body read, so the
    // 401 + Bearer challenge must arrive well under the 1.5 s budget.
    let no_auth_stalled = http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Content-Length".to_string(), "2048".to_string()),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    expect_prompt_terminal(
        port,
        "t20-a-noauth-401",
        &no_auth_stalled,
        401,
        "unauthorized",
        Some(("www-authenticate", "Bearer")),
        &mut problems,
    );

    // B: valid bearer but NO Origin -> strict-origin 403 before auth.
    let no_origin_stalled = http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Authorization".to_string(), format!("Bearer {}", h.viewer)),
            ("Content-Length".to_string(), "2048".to_string()),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    expect_prompt_terminal(
        port,
        "t20-b-no-origin-403",
        &no_origin_stalled,
        403,
        "origin",
        None,
        &mut problems,
    );

    // C: PUT -> method gate 405 with a literal `Allow: POST`.
    let put_stalled = http_request_bytes(
        "PUT",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Authorization".to_string(), format!("Bearer {}", h.viewer)),
            ("Content-Length".to_string(), "2048".to_string()),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    expect_prompt_terminal(
        port,
        "t20-c-put-405",
        &put_stalled,
        405,
        "method not allowed",
        Some(("allow", "POST")),
        &mut problems,
    );

    // Body-free keep-alive + HEAD framing on ONE connection: CL:0 ticket
    // POST (200/43) -> marker GET (exact bytes) -> HEAD (head only, correct
    // Content-Length, no body) -> another CL:0 ticket POST (200/43). The HEAD
    // response must not desync the reused connection.
    let cl0_post = RawReq::post(path)
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&h.viewer)
        .bytes();
    let mut ka = Conn::connect(port).expect("t20 keepalive connect");
    ka.write_all(&cl0_post).expect("t20 KA stage1 write");
    let r1 = ka.read_reply().expect("t20 KA stage1 reply");
    if r1.status != 200 || extract_json_string(&r1.text(), "ticket").map(|t| t.len()) != Some(43) {
        problems.push(format!(
            "t20 KA stage1 CL0 POST expected 200/43, got {}: {}",
            r1.status,
            r1.text()
        ));
    }
    if r1
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push("t20 KA stage1 must stay keep-alive".into());
    }

    let marker_get = http_request_bytes(
        "GET",
        &marker_path,
        "1.1",
        &[("Host".to_string(), host.clone())],
        &[],
    );
    ka.write_all(&marker_get).expect("t20 KA marker GET write");
    let r2 = ka.read_reply().expect("t20 KA marker GET reply");
    if r2.status != 200 || r2.body != marker {
        problems.push(format!(
            "t20 KA stage2 marker GET expected 200/{} bytes, got {}/{} bytes",
            marker.len(),
            r2.status,
            r2.body.len()
        ));
    }

    let marker_head = http_request_bytes(
        "HEAD",
        &marker_path,
        "1.1",
        &[("Host".to_string(), host.clone())],
        &[],
    );
    ka.write_all(&marker_head).expect("t20 KA HEAD write");
    let head = ka.read_head().expect("t20 KA HEAD head");
    if head.status != 200 {
        problems.push(format!("t20 HEAD expected 200, got {}", head.status));
    }
    let head_cl = head.header("content-length").unwrap_or("");
    if head_cl.parse::<usize>().ok() != Some(marker.len()) {
        problems.push(format!(
            "t20 HEAD content-length expected {}, got {head_cl:?}",
            marker.len()
        ));
    }
    if head
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push("t20 HEAD must stay keep-alive".into());
    }

    ka.write_all(&cl0_post).expect("t20 KA stage4 write");
    let r4 = ka.read_reply().expect("t20 KA stage4 reply");
    if r4.status != 200 || extract_json_string(&r4.text(), "ticket").map(|t| t.len()) != Some(43) {
        problems.push(format!(
            "t20 KA stage4 POST after HEAD expected 200/43, got {}: {}",
            r4.status,
            r4.text()
        ));
    }
    drop(ka);

    if !wait_http_get(port, &marker_path, &marker, Duration::from_secs(10)) {
        problems.push("t20 fresh marker GET failed".into());
    }
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited during t20");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t20 early-refusal/HEAD contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn qa460_t21_hostile_bare_lf_request_line_is_clean() {
    let mut h = Harness::start("t21-hostile-line", ScriptKind::Idle, Vec::new());
    let port = h.port;

    // Exact dispatch/Author vector: a real bare LF inside the request target
    // before the HTTP version. R5's relay grammar exempts the request line
    // (matching tiny_http's lenient request-line split) and forwards the block
    // verbatim; the app's legacy `/api/session/<id>` alias then runs its own
    // auth and answers cleanly (401 for this token-bearing harness with no
    // credential). The injected marker must never reach the response or the
    // captured serve logs, the reply must be bounded and prompt, and the
    // connection must close in order.
    let raw = format!(
        "GET /api/session/x\nX-Injected:1 HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Connection: close\r\n\r\n"
    );

    let mut problems = Vec::new();
    let mut conn = Conn::connect(port).expect("t21 connect");
    let started = Instant::now();
    conn.write_all(raw.as_bytes())
        .expect("t21 write hostile line");
    let reply = match conn.read_reply() {
        Ok(reply) => reply,
        Err(error) => panic!("t21 hostile request line must get a complete reply: {error}"),
    };
    if started.elapsed() > Duration::from_secs(8) {
        problems.push(format!("t21 reply took {:?} (>8s)", started.elapsed()));
    }
    if reply.status != 401 {
        problems.push(format!(
            "t21 expected clean 401 for the hostile legacy line, got {}: {}",
            reply.status,
            reply.raw_head_text()
        ));
    }
    let head_lower = reply.raw_head_text().to_ascii_lowercase();
    let body_lower = reply.text().to_ascii_lowercase();
    if head_lower.contains("x-injected") || body_lower.contains("x-injected") {
        problems.push(format!(
            "t21 injected header leaked into the response:\n{}",
            reply.raw_head_text()
        ));
    }
    match conn.wait_close(Duration::from_secs(8)) {
        close if close.is_terminal() => {}
        close => problems.push(format!(
            "t21 connection must close after the hostile reply: {}",
            close.describe()
        )),
    }
    drop(conn);

    let out_lower = h.out_text().to_ascii_lowercase();
    let err_lower = h.err_text().to_ascii_lowercase();
    if out_lower.contains("x-injected") || err_lower.contains("x-injected") {
        problems.push("t21 `X-Injected` marker leaked into a serve log".into());
    }

    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43);
    assert!(h.is_running(), "serve exited after t21");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t21 hostile request-line contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === t22-t25: R6 (`2b5e80a1`) parity hardening black-box teeth ===========

/// Exact `FrameError::BadRequest::raw_response()` wire literal emitted by
/// the relay when a request header block fails strict grammar/cap parsing
/// before any byte reaches the bridge (transport.rs `raw_response`).
const R6_RAW_400: &[u8] = b"HTTP/1.1 400 Bad Request\r\n\
    Content-Type: text/plain; charset=utf-8\r\n\
    Content-Length: 0\r\n\
    Connection: close\r\n\r\n";

const R6_UPGRADE_MESSAGE: &str = "ticket request does not accept Connection: upgrade";
const R6_TE_MESSAGE: &str = "ticket request does not accept Transfer-Encoding; send Content-Length";
const R6_CL_MISMATCH_MESSAGE: &str = "ticket request body length does not match Content-Length";

/// Build a ticket POST that carries `Transfer-Encoding: chunked` plus an
/// arbitrary raw tail (the R6 malformed-chunk vectors). Auth/Origin/Host are
/// valid so the request reaches the ticket route's TE gate.
fn r6_te_ticket_blob(port: u16, origin: &str, token: &str, tail: &[u8]) -> Vec<u8> {
    let mut blob = format!(
        "POST /api/agents/qa460a/attach-ticket HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {token}\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\
         \r\n"
    )
    .into_bytes();
    blob.extend_from_slice(tail);
    blob
}

#[test]
fn qa460_t22_r6_ticket_upgrade_refusal_and_exact_cl_mismatch() {
    let marker_name = next_web_name("t22-marker");
    let marker = b"QA460-T22-UPGRADE-PIPELINE-MARKER-7qR2kX".to_vec();
    let mut h = Harness::start(
        "t22-r6-ticket",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let token = h.viewer.clone();
    let path = "/api/agents/qa460a/attach-ticket";
    let marker_path = format!("/{marker_name}");
    let mut problems = Vec::new();

    // Case A: a `Connection: upgrade` ticket POST is refused terminally with
    // 400 JSON BEFORE any body read or herdr contact. The same write carries
    // a pipelined marker GET (`Connection: close`); the R6 sentinel
    // teardown must suppress that follow-up so the wire holds exactly one
    // status line, no sentinel bytes and a prompt EOF.
    let upgrade_blob = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {token}\r\n\
         Connection: upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: {RFC_KEY}\r\n\
         Content-Length: 0\r\n\
         \r\n\
         GET {marker_path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Connection: close\r\n\
         \r\n"
    )
    .into_bytes();
    let started = Instant::now();
    let mut up_conn = Conn::connect(port).expect("t22 case A connect");
    up_conn
        .write_all(&upgrade_blob)
        .expect("t22 case A write upgrade blob");
    let up_reply = match up_conn.read_reply() {
        Ok(reply) => reply,
        Err(error) => panic!("t22 case A expected the terminal 400 reply: {error}"),
    };
    if started.elapsed() > Duration::from_secs(8) {
        problems.push(format!(
            "t22-A upgrade refusal took {:?} (>8s)",
            started.elapsed()
        ));
    }
    if up_reply.status != 400 {
        problems.push(format!(
            "t22-A expected terminal 400, got {}: {}",
            up_reply.status,
            up_reply.text()
        ));
    }
    let expected_up_body = format!(r#"{{"error":"{R6_UPGRADE_MESSAGE}"}}"#);
    if up_reply.body != expected_up_body.as_bytes() {
        problems.push(format!(
            "t22-A exact 400 JSON body mismatch: got {:?}",
            String::from_utf8_lossy(&up_reply.body)
        ));
    }
    if extract_json_string(&up_reply.text(), "error").as_deref() != Some(R6_UPGRADE_MESSAGE) {
        problems.push(format!("t22-A error field mismatch: {}", up_reply.text()));
    }
    if !up_reply
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push(format!(
            "t22-A upgrade 400 must carry literal Connection: close:\n{}",
            up_reply.raw_head_text()
        ));
    }
    if !up_reply
        .header("content-type")
        .is_some_and(|value| value.contains("application/json"))
    {
        problems.push(format!(
            "t22-A upgrade 400 must carry JSON content-type:\n{}",
            up_reply.raw_head_text()
        ));
    }
    let up_close = up_conn.wait_close(Duration::from_secs(10));
    let up_trailing = up_close.trailing_bytes().to_vec();
    if !up_close.is_terminal() {
        problems.push(format!(
            "t22-A upgrade connection must terminate promptly: {}",
            up_close.describe()
        ));
    }
    let mut up_wire = Vec::new();
    up_wire.extend_from_slice(&up_reply.raw);
    up_wire.extend_from_slice(&up_reply.body);
    up_wire.extend_from_slice(&up_trailing);
    if count_status_lines(&up_wire) != 1 {
        problems.push(format!(
            "t22-A wire must contain exactly ONE status line, got {}; wire head: {:?}",
            count_status_lines(&up_wire),
            String::from_utf8_lossy(&up_wire[..up_wire.len().min(600)])
        ));
    }
    if up_wire.contains(&0_u8) || String::from_utf8_lossy(&up_wire).contains("spawn-close:") {
        problems.push("t22-A close sentinel (NUL / spawn-close marker) leaked to client".into());
    }
    drop(up_conn);
    if h.fake.hello_count() != 0 || h.fake.rpc_count() != 0 {
        problems.push(format!(
            "t22-A upgrade refusal must never contact herdr: hello={} rpc={}",
            h.fake.hello_count(),
            h.fake.rpc_count()
        ));
    }

    // Case B: declare Content-Length: 4096 (the lazy EqualReader path,
    // > 1024) but send only a short body and then FIN the write side.
    // tiny_http's EqualReader returns the short read as clean EOF, so the
    // route's exact-length parity arm fires -> terminal 400 mismatch.
    let partial = b"QA460-R6-CL-MISMATCH-PARTIAL-0001";
    let cl_blob = http_request_bytes(
        "POST",
        path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Origin".to_string(), origin.clone()),
            ("Authorization".to_string(), format!("Bearer {token}")),
            ("Content-Length".to_string(), "4096".to_string()),
            ("Connection".to_string(), "close".to_string()),
        ],
        partial,
    );
    let mut cl_conn = Conn::connect(port).expect("t22 case B connect");
    cl_conn
        .write_all(&cl_blob)
        .expect("t22 case B write partial CL body");
    cl_conn
        .shutdown_write()
        .expect("t22 case B half-close write (FIN)");
    let cl_reply = match cl_conn.read_reply() {
        Ok(reply) => reply,
        Err(error) => panic!("t22 case B expected the length-mismatch 400: {error}"),
    };
    if cl_reply.status != 400 {
        problems.push(format!(
            "t22-B expected exact-CL mismatch 400, got {}: {}",
            cl_reply.status,
            cl_reply.text()
        ));
    }
    let expected_cl_body = format!(r#"{{"error":"{R6_CL_MISMATCH_MESSAGE}"}}"#);
    if cl_reply.body != expected_cl_body.as_bytes() {
        problems.push(format!(
            "t22-B exact mismatch JSON body: got {:?}",
            String::from_utf8_lossy(&cl_reply.body)
        ));
    }
    if extract_json_string(&cl_reply.text(), "error").as_deref() != Some(R6_CL_MISMATCH_MESSAGE) {
        problems.push(format!("t22-B error field mismatch: {}", cl_reply.text()));
    }
    if !cl_reply
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push(format!(
            "t22-B mismatch 400 must carry Connection: close:\n{}",
            cl_reply.raw_head_text()
        ));
    }
    let cl_close = cl_conn.wait_close(Duration::from_secs(10));
    if !cl_close.is_terminal() {
        problems.push(format!(
            "t22-B mismatch connection must terminate: {}",
            cl_close.describe()
        ));
    }
    if !cl_close.trailing_bytes().is_empty() {
        problems.push(format!(
            "t22-B EOF carried {} trailing bytes: {:?}",
            cl_close.trailing_bytes().len(),
            String::from_utf8_lossy(
                &cl_close.trailing_bytes()[..cl_close.trailing_bytes().len().min(200)]
            )
        ));
    }
    let mut cl_wire = Vec::new();
    cl_wire.extend_from_slice(&cl_reply.raw);
    cl_wire.extend_from_slice(&cl_reply.body);
    cl_wire.extend_from_slice(cl_close.trailing_bytes());
    if count_status_lines(&cl_wire) != 1 {
        problems.push(format!(
            "t22-B wire must contain exactly ONE status line, got {}",
            count_status_lines(&cl_wire)
        ));
    }
    if extract_json_string(&cl_reply.text(), "ticket").is_some()
        || cl_reply
            .body
            .windows(TICKET_PREFIX.len())
            .any(|window| window == TICKET_PREFIX.as_bytes())
    {
        problems.push("t22-B mismatch refusal must not carry a minted ticket".into());
    }
    drop(cl_conn);
    if h.fake.hello_count() != 0 || h.fake.rpc_count() != 0 {
        problems.push(format!(
            "t22-B mismatch refusal must never contact herdr: hello={} rpc={}",
            h.fake.hello_count(),
            h.fake.rpc_count()
        ));
    }

    // The serve and its relay stay healthy after both refusals.
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43, "t22 healthy ticket mint after refusals");
    assert!(h.is_running(), "serve exited during t22");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t22 R6 ticket admission contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn qa460_t23_r6_framing_parity_vectors_single_response() {
    let marker_name = next_web_name("t23-marker");
    let marker = b"R6-T23-MARKER-BODY-9kD4mP".to_vec();
    let mut h = Harness::start(
        "t23-r6-framing",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let token = h.viewer.clone();
    let marker_path = format!("/{marker_name}");
    let mut problems = Vec::new();

    // Part 1 — header grammar vectors fail in parse_header_routing while the
    // automaton is still in Headers and bridge_used is false (four-branch
    // table branch 2): the relay writes the EXACT raw 400 literal straight
    // to the client and closes, with nothing forwarded to tiny_http.
    let header_vectors: [(&str, &[u8]); 3] = [
        ("vt-in-value", b"X-Bad: v\x0b"),
        ("ff-in-value", b"X-Bad: v\x0c"),
        ("spaced-field-name", b"FieldName : 1"),
    ];
    for (label, bad_line) in header_vectors {
        let mut blob = format!("GET / HTTP/1.1\r\nHost: {host}\r\n").into_bytes();
        blob.extend_from_slice(bad_line);
        blob.extend_from_slice(b"\r\n\r\n");
        let (wire, clean_eof) = raw_exchange_collect(port, &blob, Duration::from_secs(12));
        if wire != R6_RAW_400 {
            problems.push(format!(
                "[{label}] expected exact RAW_400 ({} bytes), got {} bytes: {:?}",
                R6_RAW_400.len(),
                wire.len(),
                String::from_utf8_lossy(&wire[..wire.len().min(300)])
            ));
        }
        if !clean_eof {
            problems.push(format!("[{label}] raw 400 exchange must end in clean EOF"));
        }
    }

    // Part 2 — the R6 chunk vectors error only AFTER the TE header block and
    // (for the zero-prefix shapes) `0\r\n` were validated and forwarded, so
    // the automaton is no longer in Headers (branch 1): the relay emits no
    // synthetic refusal and ends the client direction; tiny_http's ticket
    // TE gate deterministically answers the single terminal 411. The black
    // box pins the integrated R6 P1-4 invariant: exactly one response on the
    // wire, no duplicate/appended 400, no sentinel leak, no herdr contact.
    // The relay-internal FrameError::BadRequest for these vectors is pinned
    // by the author's r6_* transport unit teeth.
    let chunk_vectors: [(&str, &[u8]); 3] = [
        ("nonempty-trailer", b"0\r\nX-Foo: bar\r\n\r\n"),
        ("bare-cr-extension", b"1;x\ry\r\n"),
        ("whitespace-final-line", b"0\r\n   \r\n"),
    ];
    for (label, tail) in chunk_vectors {
        let blob = r6_te_ticket_blob(port, &origin, &token, tail);
        let mut conn = match Conn::connect(port) {
            Ok(conn) => conn,
            Err(error) => {
                problems.push(format!("[{label}] connect failed: {error}"));
                continue;
            }
        };
        if let Err(error) = conn.write_all(&blob) {
            problems.push(format!("[{label}] write failed: {error}"));
            continue;
        }
        let reply = match conn.read_reply() {
            Ok(reply) => reply,
            Err(error) => {
                problems.push(format!("[{label}] read reply failed: {error}"));
                continue;
            }
        };
        if reply.status != 411 {
            problems.push(format!(
                "[{label}] expected the single terminal 411 from the TE gate, got {}: {}",
                reply.status,
                reply.text()
            ));
        }
        let expected_body = format!(r#"{{"error":"{R6_TE_MESSAGE}"}}"#);
        if reply.body != expected_body.as_bytes() {
            problems.push(format!(
                "[{label}] 411 body mismatch: got {:?}",
                String::from_utf8_lossy(&reply.body)
            ));
        }
        if !reply
            .header("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"))
        {
            problems.push(format!(
                "[{label}] 411 must carry literal Connection: close:\n{}",
                reply.raw_head_text()
            ));
        }
        if extract_json_string(&reply.text(), "ticket").is_some()
            || reply
                .body
                .windows(TICKET_PREFIX.len())
                .any(|window| window == TICKET_PREFIX.as_bytes())
        {
            problems.push(format!("[{label}] TE refusal must not mint a ticket"));
        }
        let close = conn.wait_close(Duration::from_secs(10));
        if !close.is_terminal() {
            problems.push(format!(
                "[{label}] chunk-vector connection must terminate: {}",
                close.describe()
            ));
        }
        let mut wire = Vec::new();
        wire.extend_from_slice(&reply.raw);
        wire.extend_from_slice(&reply.body);
        wire.extend_from_slice(close.trailing_bytes());
        let status_lines = count_status_lines(&wire);
        if status_lines != 1 {
            problems.push(format!(
                "[{label}] exactly ONE HTTP response required, got {status_lines}; wire: {:?}",
                String::from_utf8_lossy(&wire[..wire.len().min(700)])
            ));
        }
        if wire.contains(&0_u8) || String::from_utf8_lossy(&wire).contains("spawn-close:") {
            problems.push(format!("[{label}] close sentinel leaked to the client"));
        }
        drop(conn);
    }
    if h.fake.hello_count() != 0 || h.fake.rpc_count() != 0 {
        problems.push(format!(
            "t23 chunk refusals must not contact herdr: hello={} rpc={}",
            h.fake.hello_count(),
            h.fake.rpc_count()
        ));
    }

    // Part 3 — branch 4: one write pairs a valid marker GET carrying
    // `Connection: close` with a second request whose header line contains
    // VT. The first block latches bridge_will_close; the second block's
    // grammar error therefore ends the client direction only. The marker
    // 200 is the sole response and the malformed bytes never produce a
    // second synthetic answer.
    let mut pipeline = http_request_bytes(
        "GET",
        &marker_path,
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    pipeline.extend_from_slice(
        format!("GET / HTTP/1.1\r\nHost: {host}\r\nX-Bad: v\x0b\r\n\r\n").as_bytes(),
    );
    let mut pipe_conn = Conn::connect(port).expect("t23 branch4 pipeline connect");
    pipe_conn
        .write_all(&pipeline)
        .expect("t23 branch4 pipeline write");
    let first = pipe_conn.read_reply().expect("t23 branch4 marker reply");
    if first.status != 200 || first.body != marker {
        problems.push(format!(
            "t23 branch4 first reply must be the marker 200 ({} bytes), got {} / {} bytes: {}",
            marker.len(),
            first.status,
            first.body.len(),
            first.text()
        ));
    }
    let pipe_close = pipe_conn.wait_close(Duration::from_secs(10));
    if !pipe_close.is_terminal() {
        problems.push(format!(
            "t23 branch4 pipeline connection must terminate: {}",
            pipe_close.describe()
        ));
    }
    let mut pipe_wire = Vec::new();
    pipe_wire.extend_from_slice(&first.raw);
    pipe_wire.extend_from_slice(&first.body);
    pipe_wire.extend_from_slice(pipe_close.trailing_bytes());
    if count_status_lines(&pipe_wire) != 1 {
        problems.push(format!(
            "t23 branch4 wire must contain exactly one status line, got {}",
            count_status_lines(&pipe_wire)
        ));
    }
    if count_status_lines(pipe_close.trailing_bytes()) != 0 {
        problems.push(
            "t23 branch4 trailing bytes after the marker reply contain another response head"
                .into(),
        );
    }
    drop(pipe_conn);

    if !wait_http_get(port, &marker_path, &marker, Duration::from_secs(10)) {
        problems.push("t23 fresh marker GET after the vector matrix failed".into());
    }
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(fresh.len(), 43, "t23 healthy ticket mint after vectors");
    assert!(h.is_running(), "serve exited during t23");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t23 R6 framing parity violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn qa460_t24_r6_head_giant_cl_413_keeps_length_zero_body() {
    let mut h = Harness::start("t24-head-413", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let host = h.host();
    let mut problems = Vec::new();

    // MAX_RELAY_CONTENT_LENGTH is 4 * 1024 * 1024; one byte over trips the
    // raw 413 cap while parsing the first header block (branch 2). R6
    // P2-4: a HEAD rejection keeps the entity Content-Length (44) but
    // emits ZERO body bytes, matching RFC 9110 HEAD semantics.
    let giant_cl = (4 * 1024 * 1024 + 1).to_string();
    let head_blob = http_request_bytes(
        "HEAD",
        "/",
        "1.1",
        &[
            ("Host".to_string(), host.clone()),
            ("Content-Length".to_string(), giant_cl.clone()),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    let mut head_conn = Conn::connect(port).expect("t24 HEAD connect");
    head_conn
        .write_all(&head_blob)
        .expect("t24 HEAD giant-CL write");
    let head = match head_conn.read_head() {
        Ok(head) => head,
        Err(error) => panic!("t24 HEAD expected the raw 413 head: {error}"),
    };
    if head.status != 413 {
        problems.push(format!("t24 HEAD expected 413, got {}", head.status));
    }
    if head.header("content-length") != Some("44") {
        problems.push(format!(
            "t24 HEAD 413 must keep Content-Length: 44, got {:?}",
            head.header("content-length")
        ));
    }
    if !head
        .header("connection")
        .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    {
        problems.push(format!(
            "t24 HEAD 413 must carry Connection: close:\n{}",
            String::from_utf8_lossy(&head.raw)
        ));
    }
    let expected_head: &[u8] = b"HTTP/1.1 413 Payload Too Large\r\n\
        Content-Type: application/json; charset=utf-8\r\n\
        Content-Length: 44\r\n\
        Connection: close\r\n\r\n";
    if head.raw != expected_head {
        problems.push(format!(
            "t24 HEAD raw head mismatch:\n got {:?}\nwant {:?}",
            String::from_utf8_lossy(&head.raw),
            String::from_utf8_lossy(expected_head)
        ));
    }
    match head_conn.wait_close(Duration::from_secs(10)) {
        CloseWait::Eof(trailing) => {
            if !trailing.is_empty() {
                problems.push(format!(
                    "t24 HEAD 413 must carry ZERO body bytes on the wire, got {} trailing: {:?}",
                    trailing.len(),
                    String::from_utf8_lossy(&trailing[..trailing.len().min(120)])
                ));
            }
        }
        close => problems.push(format!(
            "t24 HEAD connection must EOF after the head-only 413: {}",
            close.describe()
        )),
    }
    drop(head_conn);

    // Control: the identical giant CL on GET returns the same head WITH the
    // exact 44-byte JSON body (the Content-Length constant and body never
    // drift).
    let get_blob = http_request_bytes(
        "GET",
        "/",
        "1.1",
        &[
            ("Host".to_string(), host),
            ("Content-Length".to_string(), giant_cl),
            ("Connection".to_string(), "close".to_string()),
        ],
        &[],
    );
    let get_reply = raw_http_exchange(port, &get_blob);
    if get_reply.status != 413 {
        problems.push(format!(
            "t24 GET control expected 413, got {}: {}",
            get_reply.status,
            get_reply.text()
        ));
    }
    if get_reply.header("content-length") != Some("44") {
        problems.push(format!(
            "t24 GET control Content-Length must be 44, got {:?}",
            get_reply.header("content-length")
        ));
    }
    let expected_body = b"{\"error\":\"request content length too large\"}";
    if get_reply.body != expected_body.as_slice() {
        problems.push(format!(
            "t24 GET 413 body must be the exact 44-byte JSON, got {} bytes: {:?}",
            get_reply.body.len(),
            String::from_utf8_lossy(&get_reply.body)
        ));
    }

    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "t24 healthy ticket mint after HEAD/GET 413"
    );
    assert!(h.is_running(), "serve exited during t24");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t24 HEAD 413 body-suppression contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

#[test]
fn qa460_t25_r6_ws_half_close_flushes_close_before_eof() {
    let mut h = Harness::start("t25-halfclose", ScriptKind::HalfClose, Vec::new());
    let port = h.port;
    let origin = h.origin();

    // Case 1 (the R6 P2-3 headline shape, black-box mirror of the author's
    // `r6_run_session_tcp_half_close_piggyback_close_flushes_echo_before_return`):
    // the fake herdr emits RESIZE 120x40 plus one queued DATA frame; the
    // client consumes them, then sends a masked Close(1000) and immediately
    // half-closes its write side (FIN). The Close may be batched with the
    // FIN in the server's read batch; R6 must process the piggy-backed Close
    // and flush the echo (`88 02 03 e8`, code 1000, empty reason) BEFORE the
    // session returns and the socket reaches EOF.
    let ticket1 = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket1), &origin).expect("t25 session 1 upgrade");
    let ready = expect_event(&mut ws, Duration::from_secs(15), "t25 session1 ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("t25 session1 expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"cols\":120") && ready_text.contains("\"rows\":40"),
        "t25 ready dimensions mismatch: {ready_text}"
    );
    let data = expect_binary(
        &mut ws,
        Duration::from_secs(15),
        "t25 session1 queued herdr DATA",
    );
    assert_eq!(data, b"QA460-R6-HALFCLOSE-DATA");

    ws.send_close(1000).expect("t25 session1 send Close(1000)");
    ws.shutdown_write()
        .expect("t25 session1 shutdown(Write) FIN");

    let (code, reason) = expect_close(&mut ws, Duration::from_secs(15));
    assert_eq!(
        code, 1000,
        "t25 session1 must receive the echoed Close code 1000, got {code} reason={reason:?}"
    );
    assert!(
        reason.is_empty(),
        "t25 session1 echo must carry an empty reason (exact 03 e8 payload), got {reason:?}"
    );
    let trailing = ws
        .read_eof(Duration::from_secs(8))
        .expect("t25 session1 clean EOF after the Close echo");
    assert!(
        trailing.is_empty(),
        "t25 session1 bytes between Close and EOF: {:?}",
        String::from_utf8_lossy(&trailing[..trailing.len().min(120)])
    );
    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 1),
        "t25 fake herdr never recorded a ch7 CLOSE after the client half-close"
    );
    let records = h.records();
    assert!(
        !records
            .iter()
            .any(|frame| frame.channel == 7 && frame.kind == WIRE_DATA),
        "t25 observe-only violation: client bytes reached herdr as ch7 DATA: {records:?}"
    );
    drop(ws);

    // Case 2: a second session drains the same queued output and then
    // bare-FINs with NO client Close frame. The output is already flushed,
    // so the R6 half-close block returns promptly and the client sees clean
    // EOF (no hang, no stranded session); the herdr still gets its ch7
    // CLOSE for the second attach connection.
    let ticket2 = h.mint_ticket("qa460a");
    let mut ws2 = open_ws_retry(port, "qa460a", &ticket2, &origin, 5);
    let ready2 = expect_event(&mut ws2, Duration::from_secs(15), "t25 session2 ready");
    match ready2 {
        WsEvent::Message(OP_TEXT, payload) => {
            let text = String::from_utf8_lossy(&payload);
            assert!(
                text.contains("\"cols\":120") && text.contains("\"rows\":40"),
                "t25 session2 ready dimensions mismatch: {text}"
            );
        }
        other => panic!("t25 session2 expected ready Text, got {other:?}"),
    }
    let data2 = expect_binary(
        &mut ws2,
        Duration::from_secs(15),
        "t25 session2 queued herdr DATA",
    );
    assert_eq!(data2, b"QA460-R6-HALFCLOSE-DATA");
    ws2.shutdown_write()
        .expect("t25 session2 bare shutdown(Write) FIN");
    let trailing2 = ws2
        .read_eof(Duration::from_secs(10))
        .expect("t25 session2 clean EOF after bare FIN");
    assert!(
        trailing2.is_empty(),
        "t25 session2 unexpected bytes after bare FIN: {:?}",
        String::from_utf8_lossy(&trailing2[..trailing2.len().min(120)])
    );
    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 2),
        "t25 expected ch7 CLOSE frames for both sessions, got {}",
        h.ch7_close_count()
    );
    drop(ws2);

    assert!(h.is_running(), "serve exited during t25");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "t25 healthy ticket mint after half-close sessions"
    );
}

// === R7 Seed QA (head 6c5afa59): Expect latch, PreserveQueued close, ======
// === plain-FIN queued-frame race, RequestLineInfo wire parity ===============

/// Substring containment over raw wire bytes (the std slice `contains`
/// only accepts a single byte).
fn r7_contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// Parse every HTTP status code on the wire by scanning status lines
/// (`HTTP/<ver> <code> ...`). Used to prove a pipeline yields exactly one
/// response with the expected code and no appended refusal.
fn r7_status_codes(wire: &[u8]) -> Vec<u16> {
    wire.split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let mut parts = line.split(|byte| *byte == b' ');
            let version = parts.next().unwrap_or(b"");
            if !version.starts_with(b"HTTP/") {
                return None;
            }
            let code_bytes = parts.next()?;
            let text = std::str::from_utf8(code_bytes).ok()?;
            text.parse::<u16>().ok()
        })
        .collect()
}

#[test]
fn qa460_t26_r7_expect_unsupported_pipeline_only_417() {
    let marker_name = next_web_name("t26-marker");
    let marker = b"R7-T26-EXPECT-MARKER-4kQ9mP".to_vec();
    let mut h = Harness::start(
        "t26-expect-417",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let host = h.host();
    let marker_path = format!("/{marker_name}");
    let mut problems = Vec::new();

    // V1 — the R7 P1-1 headline integrated vector: request 1 carries an
    // unsupported first `Expect`; request 2 in the SAME write carries a
    // control-byte header the relay's strict grammar rejects. The Expect
    // close latch makes the relay take branch 4: the real tiny_http 417 is
    // the sole response and the relay never appends its raw 400.
    let v1 = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: {host}\r\n\
         Expect: x-unknown\r\n\
         \r\n\
         GET /two HTTP/1.1\r\n\
         Host: {host}\r\n\
         X-Bad: v\x01\r\n\
         \r\n"
    )
    .into_bytes();
    let (wire, clean_eof) = raw_exchange_collect(port, &v1, Duration::from_secs(12));
    let codes = r7_status_codes(&wire);
    if codes != vec![417] {
        problems.push(format!(
            "t26-V1 expected exactly one status line [417], got codes={codes:?} wire={:?}",
            String::from_utf8_lossy(&wire[..wire.len().min(400)])
        ));
    }
    if !r7_contains(&wire, b"HTTP/1.1 417 Expectation Failed") {
        problems.push("t26-V1 missing the real tiny_http 417 reason line".into());
    }
    if r7_contains(&wire, b"HTTP/1.1 400") {
        problems.push("t26-V1 a 400 status line was appended after the 417".into());
    }
    if r7_contains(&wire, R6_RAW_400) {
        problems.push("t26-V1 the relay raw 400 literal rode the wire".into());
    }
    let lower = wire.to_ascii_lowercase();
    if !r7_contains(&lower, b"content-length: 0") {
        problems.push("t26-V1 the 417 must carry Content-Length: 0".into());
    }
    if !clean_eof {
        problems.push("t26-V1 the 417 exchange must end in clean EOF".into());
    }

    // V2 — an EMPTY Expect value is not `100-continue`: same single 417.
    let v2 = format!("GET / HTTP/1.1\r\nHost: {host}\r\nExpect:\r\n\r\n").into_bytes();
    let (wire2, eof2) = raw_exchange_collect(port, &v2, Duration::from_secs(12));
    let codes2 = r7_status_codes(&wire2);
    if codes2 != vec![417] || !eof2 {
        problems.push(format!(
            "t26-V2 empty Expect must yield single 417 + EOF, codes={codes2:?} eof={eof2} wire={:?}",
            String::from_utf8_lossy(&wire2[..wire2.len().min(300)])
        ));
    }

    // V3 — FIRST Expect wins: unsupported first + 100-continue second still
    // fails with 417 (the later header is ignored for the decision).
    let v3 = format!(
        "GET / HTTP/1.1\r\nHost: {host}\r\nExpect: x-unknown\r\nExpect: 100-continue\r\n\r\n"
    )
    .into_bytes();
    let (wire3, eof3) = raw_exchange_collect(port, &v3, Duration::from_secs(12));
    let codes3 = r7_status_codes(&wire3);
    if codes3 != vec![417] || !eof3 {
        problems.push(format!(
            "t26-V3 first-Expect-wins must yield single 417 + EOF, codes={codes3:?} eof={eof3}"
        ));
    }

    // V4 — positive guard: a real marker GET with `Expect: 100-continue`
    // must be served 200 with the marker body (the latch must not over-fire).
    let v4 = format!(
        "GET {marker_path} HTTP/1.1\r\nHost: {host}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    let (wire4, eof4) = raw_exchange_collect(port, &v4, Duration::from_secs(12));
    let codes4 = r7_status_codes(&wire4);
    if !codes4.contains(&200) || codes4.contains(&417) {
        problems.push(format!(
            "t26-V4 marker GET expected 200 without 417, codes={codes4:?}"
        ));
    }
    if !r7_contains(&wire4, &marker) {
        problems.push("t26-V4 marker body missing from the response".into());
    }
    if !eof4 {
        problems.push("t26-V4 Connection: close marker exchange must reach EOF".into());
    }

    // The Expect failures are backend request-parse refusals: the attach
    // ticket route is never reached, so the fake herdr saw no connection.
    if h.fake.hello_count() != 0 || h.fake.rpc_count() != 0 {
        problems.push(format!(
            "t26 Expect vectors must never contact herdr: hello={} rpc={}",
            h.fake.hello_count(),
            h.fake.rpc_count()
        ));
    }
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "t26 healthy ticket mint after Expect vectors"
    );
    assert!(h.is_running(), "serve exited during t26");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t26 R7 Expect latch contract violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// R7 t27 shared shape: one session whose fake herdr emits RESIZE 120x40,
/// the ordered `data_payloads` DATA frames, then either a channel-7
/// WIRE_CLOSE carrying `reason` (Case A) or a clean UDS EOF whose fixed
/// reason is `reason` (Case B). The client must observe ready Text, every
/// binary payload in order, then Close(1000, EXACT reason bytes); echoing
/// the Close yields clean EOF, and the fake records a ch7 CLOSE with zero
/// ch7 DATA (observe-only).
fn r7_preserve_case(tag: &str, script: ScriptKind, reason: &[u8], data_payloads: &[&[u8]]) {
    let mut h = Harness::start(tag, script, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");
    let mut ws = open_ws(port, "qa460a", Some(&ticket), &origin)
        .unwrap_or_else(|error| panic!("{tag}: upgrade failed: {error}"));

    let ready = expect_event(&mut ws, Duration::from_secs(15), &format!("{tag} ready"));
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("{tag}: expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"type\":\"ready\"")
            && ready_text.contains("\"mode\":\"observe\"")
            && ready_text.contains("\"cols\":120")
            && ready_text.contains("\"rows\":40"),
        "{tag}: ready contract mismatch: {ready_text}"
    );

    for (index, expected) in data_payloads.iter().enumerate() {
        let payload = expect_binary(
            &mut ws,
            Duration::from_secs(15),
            &format!("{tag} queued DATA #{index}"),
        );
        assert_eq!(
            payload.as_slice(),
            *expected,
            "{tag}: DATA frame #{index} order/bytes mismatch"
        );
    }

    match expect_event(
        &mut ws,
        Duration::from_secs(15),
        &format!("{tag} terminal Close"),
    ) {
        WsEvent::Close(code, got_reason) => {
            assert_eq!(code, 1000, "{tag}: terminal Close code must be 1000");
            assert_eq!(
                got_reason.as_slice(),
                reason,
                "{tag}: terminal Close reason bytes mismatch"
            );
        }
        other => panic!("{tag}: expected terminal Close, got {other:?}"),
    }

    // Echo the Close promptly so the server's wait_echo handshake exits
    // without waiting for the 2 s CLOSE_GRACE backstop.
    ws.send_close(1000)
        .unwrap_or_else(|error| panic!("{tag}: echo Close failed: {error}"));
    let trailing = ws
        .read_eof(Duration::from_secs(10))
        .unwrap_or_else(|error| panic!("{tag}: clean EOF after Close echo failed: {error}"));
    assert!(
        trailing.is_empty(),
        "{tag}: bytes between Close echo and EOF: {:?}",
        String::from_utf8_lossy(&trailing[..trailing.len().min(120)])
    );

    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 1),
        "{tag}: fake herdr never recorded a ch7 CLOSE"
    );
    let records = h.records();
    assert!(
        !records
            .iter()
            .any(|frame| frame.channel == 7 && frame.kind == WIRE_DATA),
        "{tag}: observe-only violation: client-origin ch7 DATA recorded: {records:?}"
    );

    assert!(h.is_running(), "{tag}: serve exited during t27");
    assert!(
        !h.err_text().contains("panicked"),
        "{tag}: serve stderr panic:\n{}",
        h.err_text()
    );
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "{tag}: healthy ticket mint after preserve case"
    );
}

#[test]
fn qa460_t27_r7_herdr_close_and_eof_preserve_queued_frames() {
    r7_preserve_case(
        "t27-close-reason",
        ScriptKind::R7HerdrCloseReason,
        b"terminal connection closed",
        &[b"QA460-T27-TERMINAL-ONE", b"QA460-T27-TERMINAL-TWO"],
    );
    r7_preserve_case(
        "t27-herdr-eof",
        ScriptKind::R7HerdrEof,
        b"terminal connection closed",
        &[b"QA460-T27-TERMINAL-EOF"],
    );
}

#[test]
fn qa460_t28_r7_plain_fin_flushes_queued_large_payload_before_close() {
    let mut h = Harness::start("t28-fin-preserve", ScriptKind::R7FinLarge, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");

    // Raw upgrade on a socket whose client receive buffer is capped BEFORE
    // the 101 read (safe rustix SO_RCVBUF, 256 KiB request -> ~512 KiB
    // effective after kernel accounting). That is far below the 3 MiB burst,
    // so the session's WsOut tail stays unsent at the FIN.
    let mut stream = tcp_connect(port).expect("t28 connect");
    cap_tcp_recv_buffer(&stream, R7_FIN_RCVBUF).expect("t28 cap SO_RCVBUF");
    let upgrade = upgrade_request_bytes(
        port,
        "qa460a",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    stream.write_all(&upgrade).expect("t28 write upgrade");
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader).expect("t28 read 101 head");
    assert_eq!(
        head.status, 101,
        "t28 upgrade must succeed, got status {}",
        head.status
    );
    let mut ws = WsReader::from_buf(reader, head);
    ws.set_read_timeout(Duration::from_secs(20));

    // Gate the reader: give the session time to pull the 3 MiB herdr frame
    // into 192 queued WS fragments and hit backpressure against the capped
    // client buffer, THEN issue the bare TCP FIN (no WS Close). The R7
    // plain-FIN PreserveQueued arm must flush the whole queued payload and
    // append Close(1000, "client closed read side") before EOF.
    let started = Instant::now();
    thread::sleep(R7_FIN_GATE);
    ws.shutdown_write()
        .expect("t28 bare shutdown(Write) FIN without a WS Close");

    let ready = expect_event(&mut ws, Duration::from_secs(20), "t28 ready");
    match ready {
        WsEvent::Message(OP_TEXT, payload) => {
            let text = String::from_utf8_lossy(&payload);
            assert!(
                text.contains("\"type\":\"ready\"")
                    && text.contains("\"mode\":\"observe\"")
                    && text.contains("\"cols\":120")
                    && text.contains("\"rows\":40"),
                "t28 ready mismatch: {text}"
            );
        }
        other => panic!("t28 expected ready Text, got {other:?}"),
    }

    // The WsReader reassembles the 192 fragments into the exact 3 MiB
    // pattern message; this is the frame the R7 preservation arm must not
    // truncate.
    let big = expect_binary(
        &mut ws,
        Duration::from_secs(30),
        "t28 large queued DATA reassembly",
    );
    assert_eq!(
        big.len(),
        R7_FIN_PAYLOAD_LEN,
        "t28 reassembled payload length must be exactly the burst"
    );
    assert!(
        big.iter().all(|byte| *byte == 0x5A),
        "t28 reassembled payload pattern bytes mismatch"
    );

    match expect_event(&mut ws, Duration::from_secs(15), "t28 terminal Close") {
        WsEvent::Close(code, reason) => {
            assert_eq!(code, 1000, "t28 terminal Close code must be 1000");
            assert_eq!(
                reason, b"client closed read side",
                "t28 plain-FIN Close reason bytes mismatch"
            );
        }
        other => panic!("t28 expected the preserved terminal Close, got {other:?}"),
    }

    let trailing = ws
        .read_eof(Duration::from_secs(10))
        .expect("t28 clean EOF after the preserved Close");
    assert!(
        trailing.is_empty(),
        "t28 bytes between Close and EOF: {} byte(s)",
        trailing.len()
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "t28 drain took too long: {:?}",
        started.elapsed()
    );

    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 1),
        "t28 fake herdr never recorded a ch7 CLOSE"
    );
    assert!(h.is_running(), "serve exited during t28");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "t28 healthy ticket mint after the FIN race"
    );
}

#[test]
fn qa460_t29_r7_request_line_parity_wire() {
    let marker_name = next_web_name("t29-marker");
    let marker = b"R7-T29-LINE-PARITY-3wQ8mZ".to_vec();
    let mut h = Harness::start(
        "t29-line-parity",
        ScriptKind::Idle,
        vec![(marker_name.clone(), marker.clone())],
    );
    let port = h.port;
    let host = h.host();
    let marker_path = format!("/{marker_name}");
    let mut problems = Vec::new();

    // T1 — a leading TAB before HEAD plus `Content-Length: 4194305`
    // (4 MiB + 1): R7 RequestLineInfo trims the line and classifies the
    // method as HEAD, so the relay's oversized-CL guard emits the exact
    // HEAD-only raw 413 head (declared Content-Length: 44, ZERO body
    // bytes) and closes cleanly.
    let tab_head_blob = format!(
        "\tHEAD /big HTTP/1.1\r\nHost: {host}\r\nContent-Length: 4194305\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    let mut conn = Conn::connect(port).expect("t29 T1 connect");
    conn.write_all(&tab_head_blob)
        .expect("t29 T1 write tab-HEAD blob");
    let head = match conn.read_head() {
        Ok(head) => head,
        Err(error) => panic!("t29 T1 expected the raw 413 head: {error}"),
    };
    if head.status != 413 {
        problems.push(format!("t29-T1 expected 413, got {}", head.status));
    }
    if head.header("content-length") != Some("44") {
        problems.push(format!(
            "t29-T1 413 head must declare Content-Length: 44, got {:?}",
            head.header("content-length")
        ));
    }
    let expected_t1_head: &[u8] = b"HTTP/1.1 413 Payload Too Large\r\n\
        Content-Type: application/json; charset=utf-8\r\n\
        Content-Length: 44\r\n\
        Connection: close\r\n\
        \r\n";
    if head.raw != expected_t1_head {
        problems.push(format!(
            "t29-T1 exact raw 413 head mismatch:\n got {:?}\nwant {:?}",
            String::from_utf8_lossy(&head.raw),
            String::from_utf8_lossy(expected_t1_head)
        ));
    }
    match conn.wait_close(Duration::from_secs(10)) {
        CloseWait::Eof(trailing) => {
            if !trailing.is_empty() {
                problems.push(format!(
                    "t29-T1 HEAD 413 must carry zero body/trailing bytes, got {}: {:?}",
                    trailing.len(),
                    String::from_utf8_lossy(&trailing[..trailing.len().min(120)])
                ));
            }
        }
        close => problems.push(format!(
            "t29-T1 connection must EOF after HEAD 413: {}",
            close.describe()
        )),
    }
    drop(conn);

    // T2 — leading spaces before an `HTTP/1.0` request line are trimmed by
    // the relay and tiny_http alike: the marker GET is served 200 with the
    // marker body (the status line may read HTTP/1.0), and no 400/417 appears.
    let http10_blob = format!("  GET {marker_path} HTTP/1.0\r\n\r\n").into_bytes();
    let (wire2, eof2) = raw_exchange_collect(port, &http10_blob, Duration::from_secs(12));
    let codes2 = r7_status_codes(&wire2);
    if codes2 != vec![200] {
        problems.push(format!(
            "t29-T2 spaced HTTP/1.0 marker GET expected [200], got {codes2:?}"
        ));
    }
    if !r7_contains(&wire2, b" 200 OK") {
        problems.push("t29-T2 missing a ` 200 OK` status line".into());
    }
    if !r7_contains(&wire2, &marker) {
        problems.push("t29-T2 marker body missing from the HTTP/1.0 response".into());
    }
    if r7_contains(&wire2, b"400 Bad Request") || r7_contains(&wire2, b"417 Expectation") {
        problems.push("t29-T2 request-line trim must not produce a 400/417".into());
    }
    if !eof2 {
        problems.push("t29-T2 HTTP/1.0 default close must reach clean EOF".into());
    }

    // T3 — `HTTP/1.9` is an unsupported version -> tiny_http WrongRequestLine
    // answers with a HARDCODED `HTTP/1.1 400 Bad Request` and closes; the
    // wire carries exactly one status line.
    let v19_blob =
        format!("GET / HTTP/1.9\r\nHost: {host}\r\nConnection: close\r\n\r\n").into_bytes();
    let (wire3, eof3) = raw_exchange_collect(port, &v19_blob, Duration::from_secs(12));
    let codes3 = r7_status_codes(&wire3);
    if codes3 != vec![400] {
        problems.push(format!(
            "t29-T3 HTTP/1.9 expected a single [400], got {codes3:?} wire={:?}",
            String::from_utf8_lossy(&wire3[..wire3.len().min(300)])
        ));
    }
    if !r7_contains(&wire3, b"HTTP/1.1 400 Bad Request") {
        problems
            .push("t29-T3 WrongRequestLine 400 must use the hardcoded HTTP/1.1 status line".into());
    }
    if count_status_lines(&wire3) != 1 {
        problems.push(format!(
            "t29-T3 exactly one HTTP/1.1 status line expected, got {}",
            count_status_lines(&wire3)
        ));
    }
    if !eof3 {
        problems.push("t29-T3 WrongRequestLine response must end in clean EOF".into());
    }

    if h.fake.hello_count() != 0 || h.fake.rpc_count() != 0 {
        problems.push(format!(
            "t29 request-line parity vectors must never contact herdr: hello={} rpc={}",
            h.fake.hello_count(),
            h.fake.rpc_count()
        ));
    }
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "t29 healthy ticket mint after line-parity vectors"
    );
    assert!(h.is_running(), "serve exited during t29");
    assert!(
        !h.err_text().contains("panicked"),
        "serve stderr panic:\n{}",
        h.err_text()
    );
    assert!(
        problems.is_empty(),
        "t29 R7 request-line parity violated ({} problem(s)):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

// === R8 t31/t32: close-grace progress extension + busy-refusal isolation ====

/// A `Read`/`Write` adapter over a blocking `TcpStream` that caps every read
/// to `chunk` bytes and pauses `pace` after each positive read. Wrapping it in
/// a `BufReader` and driving the existing WS codec makes the client consume
/// the server's outbound frames at a deterministic slow rate; together with
/// the capped `SO_RCVBUF` the server-side writes stay backpressured in
/// lockstep with the paced drain for the whole close window.
struct PacedReader {
    inner: TcpStream,
    chunk: usize,
    pace: Duration,
}

impl PacedReader {
    fn new(inner: TcpStream, chunk: usize, pace: Duration) -> Self {
        Self { inner, chunk, pace }
    }
}

impl SocketTimeout for PacedReader {
    fn set_socket_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }
}

impl Read for PacedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let cap = buf.len().min(self.chunk);
        let n = self.inner.read(&mut buf[..cap])?;
        if n > 0 {
            thread::sleep(self.pace);
        }
        Ok(n)
    }
}

impl Write for PacedReader {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Read a raw client socket until EOF/reset or `timeout` elapses, accumulating
/// every byte received. Returns `(terminated, bytes)`: `terminated` is true
/// for clean EOF or any read error that severs the connection (reset/aborted/
/// broken pipe), false only when the deadline expires with the socket open.
fn drain_until_closed(stream: &mut TcpStream, timeout: Duration) -> (bool, Vec<u8>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut buf = [0_u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return (true, bytes),
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                if Instant::now() >= deadline {
                    return (false, bytes);
                }
            }
            Err(_) => return (true, bytes),
        }
    }
}

/// t31 (R8 P1-1): a slow but ACTIVE reader draining a ~2 MiB queued burst
/// for more than the fixed 2 s `CLOSE_GRACE` after the herdr terminal
/// WIRE_CLOSE must still receive every ordered frame and the exact 1000 Close.
/// The R8 `CloseDown::extend_on_progress` anchor refresh is what keeps the
/// preservation close alive past 2 s; on R7 the anchor is fixed at close
/// initiation, the grace fires at ~2 s and the tail/Close are truncated.
#[test]
fn qa460_t31_r8_slow_reader_progress_extends_close_grace() {
    let mut h = Harness::start("t31-slow-grace", ScriptKind::R8SlowDrain, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460a");

    // Raw upgrade on a socket whose receive buffer is capped BEFORE the 101
    // read; the WS codec then reads through the pacing adapter.
    let stream = tcp_connect(port).expect("t31 connect");
    cap_tcp_recv_buffer(&stream, T31_SLOW_RCVBUF).expect("t31 cap SO_RCVBUF");
    let upgrade = upgrade_request_bytes(
        port,
        "qa460a",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    let mut paced = PacedReader::new(stream, T31_PACE_CHUNK, T31_PACE_DELAY);
    paced.write_all(&upgrade).expect("t31 write upgrade");
    paced.flush().expect("t31 flush upgrade");
    let mut reader = BufReader::new(paced);
    let head = read_http_head(&mut reader).expect("t31 read 101 head");
    assert_eq!(
        head.status, 101,
        "t31 upgrade must succeed, got status {}",
        head.status
    );
    assert_eq!(
        head.header("sec-websocket-accept"),
        Some(RFC_ACCEPT),
        "t31 RFC 6455 accept mismatch"
    );
    let mut ws = WsReader::from_buf(reader, head);
    ws.set_read_timeout(Duration::from_secs(30));

    let ready = expect_event(&mut ws, Duration::from_secs(20), "t31 ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("t31 expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"type\":\"ready\"")
            && ready_text.contains("\"mode\":\"observe\"")
            && ready_text.contains("\"cols\":120")
            && ready_text.contains("\"rows\":40"),
        "t31 ready contract mismatch: {ready_text}"
    );

    let head_marker = expect_binary(&mut ws, Duration::from_secs(20), "t31 HEAD marker");
    assert_eq!(
        head_marker.as_slice(),
        T31_HEAD_MARKER,
        "t31 HEAD marker order/bytes mismatch"
    );

    // The single ~2 MiB herdr DATA frame is fragmented into 128 WS frames and
    // reassembled by the codec; every byte must survive the >2 s drain.
    let big = expect_binary(&mut ws, Duration::from_secs(30), "t31 slow 2 MiB burst");
    assert_eq!(
        big.len(),
        T31_SLOW_PAYLOAD_LEN,
        "t31 burst length must be exactly the queued payload (truncation?)"
    );
    assert!(
        big.iter().all(|byte| *byte == T31_PATTERN),
        "t31 burst pattern bytes mismatch"
    );

    let tail_marker = expect_binary(&mut ws, Duration::from_secs(20), "t31 TAIL marker");
    assert_eq!(
        tail_marker.as_slice(),
        T31_TAIL_MARKER,
        "t31 TAIL marker order/bytes mismatch"
    );

    let close_event = expect_event(&mut ws, Duration::from_secs(30), "t31 terminal Close");
    let (close_code, close_reason) = match close_event {
        WsEvent::Close(code, reason) => (code, reason),
        other => panic!("t31 expected terminal Close, got {other:?}"),
    };
    let close_received_at = Instant::now();
    assert_eq!(close_code, 1000, "t31 terminal Close code must be 1000");
    assert_eq!(
        close_reason.as_slice(),
        T31_CLOSE_REASON,
        "t31 terminal Close reason bytes mismatch"
    );

    // The timing tooth: the interval from the fake's WIRE_CLOSE write (the
    // server's close-initiation proxy) to the fully parsed Close frame must
    // exceed the fixed 2 s grace with margin. The client-controlled pacing
    // makes the lower bound deterministic regardless of server speed.
    let mark = h
        .fake
        .r8_close_started()
        .expect("t31 fake recorded the WIRE_CLOSE mark");
    let after_close = close_received_at.duration_since(mark);
    eprintln!("qa460-t31 timing: fake-close-mark -> Close frame = {after_close:?}");
    assert!(
        after_close >= T31_MIN_AFTER_CLOSE,
        "t31 drain lasted only {after_close:?} after the herdr Close; expected >= \
         {T31_MIN_AFTER_CLOSE:?} past the 2 s CLOSE_GRACE (R8 progress extension missing?)"
    );
    assert!(
        after_close < T31_MAX_AFTER_CLOSE,
        "t31 close-window drain implausibly slow: {after_close:?}"
    );

    // Echo the Close promptly so the preserved session exits on the echo path
    // rather than waiting for a grace backstop; then require clean EOF.
    ws.send_close(1000).expect("t31 echo Close");
    let trailing = ws
        .read_eof(Duration::from_secs(10))
        .expect("t31 clean EOF after Close echo");
    assert!(
        trailing.is_empty(),
        "t31 bytes between Close echo and EOF: {} byte(s)",
        trailing.len()
    );

    assert!(
        wait_until(Duration::from_secs(10), || h.ch7_close_count() >= 1),
        "t31 fake herdr never recorded a ch7 CLOSE"
    );
    let records = h.records();
    assert!(
        !records
            .iter()
            .any(|frame| frame.channel == 7 && frame.kind == WIRE_DATA),
        "t31 observe-only violation: client-origin ch7 DATA recorded: {records:?}"
    );
    assert!(h.is_running(), "t31 serve exited during the slow drain");
    assert!(
        !h.err_text().contains("panicked"),
        "t31 serve stderr panic:\n{}",
        h.err_text()
    );
    let fresh = h.mint_ticket("qa460a");
    assert_eq!(
        fresh.len(),
        43,
        "t31 healthy ticket mint after the slow drain"
    );
}

/// t32 (R8 P2-4): under a saturated Workers queue, a pipelined excess request
/// on a connection that already holds an in-flight request is shed O(1)
/// (front connection severed, no 503 written), while an unrelated fresh idle
/// connection receives the exact queue-busy 503 promptly. The 16 parked PLAIN
/// keep-alive ticket-POST connections hold all `MAX_IN_FLIGHT` workers blocked
/// in the scripted herdr attach handshake (the ticket route runs
/// `open_attach` before answering); the 1024-request fill blob fills
/// `MAX_REQUEST_QUEUE`; the 1025th probe is the deterministic saturation
/// barrier. Holders must be plain requests, not upgrades: tiny_http stops
/// parsing a bridge connection after a `Connection: upgrade` request
/// (`ClientConnection::next` sets `no_more_requests`), so a late pipelined
/// frame behind an upgrade-shaped A1 never reaches `BoundServer::recv` and
/// cannot exercise the per-conn shed. Plain HTTP/1.1 keep-alive keeps the
/// bridge parse loop live and drives the exact R8 `ConnectionInFlight` path.
#[test]
fn qa460_t32_r8_busy_refusals_pipelined_conn_isolation() {
    let mut h = Harness::start("t32-busy-isolation", ScriptKind::T32Park, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let viewer = h.viewer.clone();

    // Arm the park gate before opening the holders: the armed T32Park fake
    // reads each attach request frame, counts the park and withholds the
    // attach reply forever, so every holder worker stays blocked inside
    // `open_attach` with its receive-loop `InFlightGuard` alive (one count
    // per holder front connection). No ticket mint phase is needed: the
    // holder POST itself is the ticket route call that performs the eager
    // attach handshake.
    h.fake.arm_t32_park();
    let mut parks: Vec<TcpStream> = Vec::with_capacity(T32_PARK_COUNT);
    for i in 0..T32_PARK_COUNT {
        let address = format!("qa460t32{i}");
        let mut stream = tcp_connect(port).expect("t32 holder connect");
        let holder = format!(
            "POST /api/agents/{address}/attach-ticket HTTP/1.1\r\n\
             Host: {host}\r\n\
             Origin: {origin}\r\n\
             Authorization: Bearer {viewer}\r\n\
             Content-Length: 0\r\n\
             \r\n"
        );
        stream
            .write_all(holder.as_bytes())
            .expect("t32 holder POST write");
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("t32 holder read timeout");
        parks.push(stream);
    }
    // Hardened park barrier. The legacy one-shot `wait_until(25s)` once saw
    // 15/16 under the full `--test-threads=16` matrix (R11 first matrix run,
    // round 2: the same barrier-sync stall class as the R10 cold t36 run;
    // the structurally identical hardened t39 barrier reached 16 on its
    // first poll in that very same round and rounds 1/3 were 38/0/0). The
    // 45 s bounded loop with 5 s progress and rich failure diagnostics does
    // NOT weaken the exact `>= T32_PARK_COUNT` requirement.
    let park_deadline = Instant::now() + Duration::from_secs(45);
    let mut park_progress_at = Instant::now();
    let parked_total = loop {
        let count = h.fake.parked_count();
        if count >= T32_PARK_COUNT as u64 {
            break count;
        }
        if Instant::now() >= park_deadline {
            break count;
        }
        if park_progress_at.elapsed() >= Duration::from_secs(5) {
            eprintln!(
                "qa460-t32 park barrier progress: parked={count}/{T32_PARK_COUNT} \
                 holders={T32_PARK_COUNT} hellos={} framed={} rpc={} serve_running={}",
                h.fake.hello_count(),
                h.fake.framed_count(),
                h.fake.rpc_count(),
                h.is_running()
            );
            park_progress_at = Instant::now();
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        parked_total >= T32_PARK_COUNT as u64,
        "t32: only {parked_total}/{T32_PARK_COUNT} holder herdr connections reached the parked handshake; \
         fake hellos={} framed={} rpc={} serve_running={} serve.err tail:\n{}",
        h.fake.hello_count(),
        h.fake.framed_count(),
        h.fake.rpc_count(),
        h.is_running(),
        h.err_text()
    );
    // Brief settle so every parked worker is observably active before the
    // queue-filling blob is offered.
    thread::sleep(Duration::from_millis(250));

    // One fill connection carries exactly MAX_REQUEST_QUEUE body-free GETs
    // (admitted into the Workers queue, each holding this conn's in-flight
    // count) plus a 1025th probe. With 16 active parks the outstanding count
    // is 16 + 1024 = 1040 = the Workers cap, so the probe's offer fails and
    // the R8 idle check sees count 1024 -> shed the fill conn. Its closure is
    // the deterministic queue-saturation barrier (on R7 the same refusal would
    // queue a 503 whose ordered writer pins a busy worker behind the blob).
    let mut fill = tcp_connect(port).expect("t32 fill connect");
    let mut blob = String::new();
    for i in 0..T32_FILL_QUEUE {
        let _ = write!(
            blob,
            "GET /qa460-t32-fill-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        );
    }
    let _ = write!(
        blob,
        "GET /qa460-t32-fill-probe HTTP/1.1\r\nHost: {host}\r\n\r\n"
    );
    fill.write_all(blob.as_bytes())
        .expect("t32 fill blob write");
    let (fill_closed, fill_bytes) = drain_until_closed(&mut fill, Duration::from_secs(8));
    assert!(
        fill_closed,
        "t32: the queue-cap probe must shed and close the fill conn; \
         {} trailing byte(s)",
        fill_bytes.len()
    );
    eprintln!("qa460-t32 fill conn shed after the 1025th probe");

    // Conn B is a fresh idle connection; its request is issued concurrently
    // with the A-excess fan-out so scheduling order cannot bias the result.
    let b_request =
        format!("GET /qa460-t32-b-observer HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
            .into_bytes();
    let b_handle = thread::spawn(move || {
        let mut stream = tcp_connect(port).expect("t32 B connect");
        let started = Instant::now();
        stream.write_all(&b_request).expect("t32 B write");
        let mut reader = BufReader::new(stream);
        let head = read_http_head(&mut reader).expect("t32 B response head");
        let body = read_body(&mut reader, &head);
        (head.status, body, started.elapsed())
    });

    // Six holder conns each receive a pipelined excess A2 behind their held
    // plain ticket-POST request. Every one must be shed (front closed) with
    // NO 503 bytes; pre-R8 these refusals enqueue and pin the busy-refuser
    // threads on chained SequentialWriters behind the held A1 responses.
    let mut a_latencies = Vec::with_capacity(T32_A_EXCESS);
    for (i, park) in parks.iter_mut().enumerate().take(T32_A_EXCESS) {
        let started = Instant::now();
        let a2 = format!("GET /qa460-t32-a2-excess-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        park.write_all(a2.as_bytes())
            .unwrap_or_else(|error| panic!("t32 A{i} A2 write failed: {error}"));
        let (closed, bytes) = drain_until_closed(park, T32_SHED_TIMEOUT);
        let latency = started.elapsed();
        a_latencies.push(latency);
        assert!(
            closed,
            "t32: holder conn A{i} was not shed after the pipelined excess; \
             {} trailing byte(s): {:?}",
            bytes.len(),
            String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
        );
        assert!(
            !bytes
                .windows(b"HTTP/1.1 503".len())
                .any(|window| window == b"HTTP/1.1 503"),
            "t32: shed conn A{i} must never receive a 503, got {} byte(s): {:?}",
            bytes.len(),
            String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
        );
        assert!(
            latency < T32_B_LATENCY_CEILING,
            "t32: A{i} shed latency {latency:?} exceeds the O(1) ceiling"
        );
        eprintln!(
            "qa460-t32 A{i} shed in {latency:?} ({} trailing bytes)",
            bytes.len()
        );
    }
    eprintln!(
        "qa460-t32 A-excess shed latency ms: {:?}",
        a_latencies
            .iter()
            .map(Duration::as_millis)
            .collect::<Vec<_>>()
    );

    let (b_status, b_body, b_latency) = b_handle.join().expect("t32 B thread join");
    let b_text = String::from_utf8_lossy(&b_body);
    eprintln!("qa460-t32 B: status={b_status} latency={b_latency:?} body={b_text}");
    assert_eq!(b_status, 503, "t32: unrelated idle conn B must receive 503");
    assert!(
        b_text.contains("\"error\":\"busy: too many requests at once\""),
        "t32: B busy body mismatch: {b_text}"
    );
    assert!(
        b_latency < T32_B_LATENCY_CEILING,
        "t32: B 503 latency {b_latency:?} exceeds {T32_B_LATENCY_CEILING:?}"
    );

    // The overload must leave the serve process healthy and must not miss the
    // relay's 50 ms abort gate or trigger a panic boundary. The remaining
    // holder conns and the fill/B sockets drop at end of scope; Harness::Drop
    // SIGKILLs the serve with its 16 workers still blocked in the fake park.
    assert!(
        h.is_running(),
        "t32: serve exited during the busy-isolation overload"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t32: serve stderr panic:\n{err_text}"
    );
    assert!(
        !err_text.contains("did not sever"),
        "t32: an in-flight shed missed its 50 ms abort gate:\n{err_text}"
    );
}

/// Spawn a fresh idle observer connection that issues one body-free GET with
/// `Connection: close` and returns `(status, body, latency since connect)`.
/// Used by t34 to prove unrelated service stays prompt while a lazy-body shed
/// is cleaned up off the receive thread.
fn spawn_t34_observer(
    port: u16,
    path: &'static str,
) -> thread::JoinHandle<(u16, Vec<u8>, Duration)> {
    thread::spawn(move || {
        let mut stream = tcp_connect(port).expect("t34 observer connect");
        let started = Instant::now();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .expect("t34 observer write");
        let mut reader = BufReader::new(stream);
        let head = read_http_head(&mut reader).expect("t34 observer response head");
        let body = read_body(&mut reader, &head);
        (head.status, body, started.elapsed())
    })
}

/// t33 (R9 P1-1, mandated R9 dispatch): a WS peer that keeps sending masked
/// Ping frames after the server's terminal Close WITHOUT echoing Close must
/// observe ZERO Pong frames after that Close, the pre-close Ping/Pong parity
/// must hold, and the session must exit at the ~2 s `CLOSE_GRACE` backstop
/// (client-observed Close->EOF inside [1.5 s, 6 s]) despite the Ping flood.
/// On R8 the Ping arm was unconditional and every spam Ping queued a Pong;
/// the positive Pong flushes refreshed `CloseDown::since` forever, pinning
/// the session past the ceiling with one Pong per Ping.
#[test]
fn qa460_t33_r9_ping_spam_after_close_no_pong_bounded_grace() {
    let mut h = Harness::start("t33-ping-spam", ScriptKind::R9PingSpam, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460t33");

    // Raw upgrade on a plain socket (normal-paced reader: the Close must be
    // flushed promptly so the 2 s anchor is not confounded by slow drain).
    let mut stream = tcp_connect(port).expect("t33 connect");
    stream.set_nodelay(true).expect("t33 TCP_NODELAY");
    let upgrade = upgrade_request_bytes(
        port,
        "qa460t33",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    stream.write_all(&upgrade).expect("t33 write upgrade");
    stream.flush().expect("t33 flush upgrade");
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader).expect("t33 read 101 head");
    assert_eq!(
        head.status, 101,
        "t33 upgrade must succeed, got status {}",
        head.status
    );
    assert_eq!(
        head.header("sec-websocket-accept"),
        Some(RFC_ACCEPT),
        "t33 RFC 6455 accept mismatch"
    );
    let mut ws = WsReader::from_buf(reader, head);
    ws.set_read_timeout(Duration::from_secs(20));

    let ready = expect_event(&mut ws, Duration::from_secs(20), "t33 ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("t33 expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"type\":\"ready\"")
            && ready_text.contains("\"mode\":\"observe\"")
            && ready_text.contains("\"cols\":120")
            && ready_text.contains("\"rows\":40"),
        "t33 ready contract mismatch: {ready_text}"
    );

    let marker = expect_binary(&mut ws, Duration::from_secs(20), "t33 DATA marker");
    assert_eq!(
        marker.as_slice(),
        T33_DATA_MARKER,
        "t33 DATA marker order/bytes mismatch"
    );

    // Phase A — deterministic pre-close Ping/Pong parity. The fake settles
    // 800 ms after the DATA marker before its WIRE_CLOSE, so this Ping is
    // processed while `close_sent` is false and its Pong is ordered before
    // the terminal Close on the single outbound frame queue.
    ws.send_frame(OP_PING, T33_PRE_PING_PAYLOAD)
        .expect("t33 send pre-close Ping");
    let pre_pong = expect_event(&mut ws, Duration::from_secs(5), "t33 pre-close Pong");
    match pre_pong {
        WsEvent::Pong(payload) => assert_eq!(
            payload.as_slice(),
            T33_PRE_PING_PAYLOAD,
            "t33 pre-close Pong payload mismatch"
        ),
        other => panic!("t33 expected the pre-close Pong, got {other:?}"),
    }

    // The terminal Close is the next scripted server frame.
    let close_event = expect_event(&mut ws, Duration::from_secs(10), "t33 terminal Close");
    let (close_code, close_reason) = match close_event {
        WsEvent::Close(code, reason) => (code, reason),
        other => panic!("t33 expected terminal Close, got {other:?}"),
    };
    let t_close = Instant::now();
    assert_eq!(close_code, 1000, "t33 terminal Close code must be 1000");
    assert_eq!(
        close_reason.as_slice(),
        T33_CLOSE_REASON,
        "t33 terminal Close reason bytes mismatch"
    );

    // Phase B — Ping spam from t_close, never a Close echo. The writer uses
    // a cloned socket handle (concurrent writes; the main thread owns reads).
    let spam_stop = Arc::new(AtomicBool::new(false));
    let spam_stop_writer = Arc::clone(&spam_stop);
    let spam_writer = ws
        .reader
        .get_ref()
        .try_clone()
        .expect("t33 clone socket for the spam writer");
    let pinger = thread::spawn(move || -> u64 {
        let mut writer = spam_writer;
        let deadline = Instant::now() + T33_SPAM_DEADLINE;
        let mut sent = 0_u64;
        let mut seq = 0_u32;
        while !spam_stop_writer.load(Ordering::Relaxed) && Instant::now() < deadline {
            let frame = mask_frame(OP_PING, true, &seq.to_le_bytes(), T33_SPAM_MASK);
            if writer.write_all(&frame).is_err() {
                break;
            }
            sent += 1;
            seq = seq.wrapping_add(1);
            thread::sleep(T33_SPAM_INTERVAL);
        }
        sent
    });

    // Classify every frame after the Close with arrival order. On R9 the
    // post-Close Ping arm drops all spam Pings (`if close_sent { continue; }`)
    // and the loop-top fresh-clock grace check exits at the 2 s backstop.
    ws.set_read_timeout(Duration::from_millis(250));
    let mut post_close_pongs = 0_u64;
    let mut extra_closes = 0_u64;
    let mut observed: Vec<String> = Vec::new();
    let eof_deadline = t_close + T33_EOF_DEADLINE;
    let mut t_eof: Option<Instant> = None;
    loop {
        if Instant::now() >= eof_deadline {
            break;
        }
        match ws.next_event() {
            Ok(Some(WsEvent::Pong(payload))) => {
                post_close_pongs += 1;
                if observed.len() < 8 {
                    observed.push(format!("Pong(len={})", payload.len()));
                }
            }
            Ok(Some(WsEvent::Close(code, reason))) => {
                extra_closes += 1;
                if observed.len() < 8 {
                    observed.push(format!(
                        "Close({code},{})",
                        String::from_utf8_lossy(&reason)
                    ));
                }
            }
            Ok(Some(WsEvent::Message(opcode, payload))) => {
                if observed.len() < 8 {
                    observed.push(format!("Message(op={opcode},len={})", payload.len()));
                }
            }
            Ok(Some(WsEvent::Ping(payload))) => {
                if observed.len() < 8 {
                    observed.push(format!("ServerPing(len={})", payload.len()));
                }
            }
            Ok(None) => {
                t_eof = Some(Instant::now());
                break;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                ) =>
            {
                t_eof = Some(Instant::now());
                break;
            }
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                // 250 ms read slice; keep polling until the EOF deadline.
            }
            Err(error) => panic!("t33 Phase B read error: {error}"),
        }
    }
    spam_stop.store(true, Ordering::Relaxed);
    let pings_sent = pinger.join().expect("t33 pinger thread join");
    let t_eof = t_eof.expect(
        "t33: the server never reached EOF after the terminal Close within the deadline \
         (R8 anchor-renewal pin?); post_close_pongs={post_close_pongs} pings_sent={pings_sent}",
    );
    let close_to_eof = t_eof.duration_since(t_close);
    eprintln!(
        "qa460-t33 timing: close->eof={}ms post_close_pongs={post_close_pongs} \
         pings_sent={pings_sent} extra_closes={extra_closes} observed={observed:?}",
        close_to_eof.as_millis()
    );
    if let Some(mark) = h.fake.r8_close_started() {
        eprintln!(
            "qa460-t33 timing: fake WIRE_CLOSE mark -> Close frame = {:?}",
            t_close.duration_since(mark)
        );
    }

    // The R9 tooth: positional zero-Pong after the terminal Close.
    assert_eq!(
        post_close_pongs, 0,
        "t33 R9 violation: {post_close_pongs} Pong frame(s) after the terminal Close \
         (unconditional Ping arm / grace-anchor renewal regression); observed={observed:?}"
    );
    assert_eq!(
        extra_closes, 0,
        "t33: unexpected extra Close frame(s) after the terminal Close: {observed:?}"
    );
    assert!(
        close_to_eof >= T33_CLOSE_TO_EOF_FLOOR,
        "t33: Close->EOF only {close_to_eof:?}, below the {T33_CLOSE_TO_EOF_FLOOR:?} \
         grace floor (early-close regression?)"
    );
    assert!(
        close_to_eof <= T33_CLOSE_TO_EOF_CEILING,
        "t33: Close->EOF {close_to_eof:?} exceeds the {T33_CLOSE_TO_EOF_CEILING:?} ceiling; \
         the Ping flood is pinning the session (R8 progress-anchor renewal \
         regression); post_close_pongs={post_close_pongs} pings_sent={pings_sent} \
         observed={observed:?}"
    );
    assert!(
        pings_sent >= T33_MIN_PINGS_SENT,
        "t33: spam thread sent only {pings_sent} Pings before EOF (cadence/thread issue)"
    );

    // Post-health: the serve survived the close window with no panic and the
    // ticket path still mints a full 43-char token.
    assert!(
        h.is_running(),
        "t33: serve exited during the Ping-spam close window"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t33: serve stderr panic:\n{err_text}"
    );
    let fresh = h.mint_ticket("qa460t33");
    assert_eq!(
        fresh.len(),
        43,
        "t33: healthy ticket mint after the Ping-spam close window"
    );
}

/// t34 (R9 P1-2, mandated R9 dispatch): under the proven t32 overload
/// topology (16 T32Park holders pinning all `MAX_IN_FLIGHT` workers; one fill
/// connection coalescing 1024 queue-filling GETs plus the 1025th probe as
/// the saturation barrier), one parked holder receives a pipelined A2 that
/// is a headers-only `Content-Length: 4096` POST — a lazy `EqualReader`
/// body (`> 1024`) with no body bytes. The R9 `BusyRefusals::shed` bounds
/// the live relay abort at 50 ms and moves the blocking writer/body cleanup
/// to the dedicated `"serve-shed"` `ShedReaper` thread, so the shared
/// receive loop keeps servicing unrelated fresh connections: the lazy A
/// holder front conn is severed promptly (no 503 bytes), and concurrent
/// idle observers B/C each receive the exact queue-busy 503 within the
/// latency ceiling. On R8 the same lazy bundle was dropped inline on the
/// receive thread (`drop(request.into_writer())` -> `EqualReader::drop`
/// drain); the test guards the off-loop isolation contract end-to-end.
#[test]
fn qa460_t34_r9_lazy_body_shed_reaper_b_isolation() {
    let mut h = Harness::start("t34-lazy-shed", ScriptKind::T32Park, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let viewer = h.viewer.clone();

    // Same armed-park setup as t32: 16 plain keep-alive ticket-POST holders
    // block inside the scripted herdr attach handshake with one InFlightGuard
    // per front connection.
    h.fake.arm_t32_park();
    let mut parks: Vec<TcpStream> = Vec::with_capacity(T32_PARK_COUNT);
    for i in 0..T32_PARK_COUNT {
        let address = format!("qa460t34{i}");
        let mut stream = tcp_connect(port).expect("t34 holder connect");
        let holder = format!(
            "POST /api/agents/{address}/attach-ticket HTTP/1.1\r\n\
             Host: {host}\r\n\
             Origin: {origin}\r\n\
             Authorization: Bearer {viewer}\r\n\
             Content-Length: 0\r\n\
             \r\n"
        );
        stream
            .write_all(holder.as_bytes())
            .expect("t34 holder POST write");
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("t34 holder read timeout");
        parks.push(stream);
    }
    assert!(
        wait_until(Duration::from_secs(25), || h.fake.parked_count()
            >= T32_PARK_COUNT as u64),
        "t34: only {}/{} holder herdr connections reached the parked handshake",
        h.fake.parked_count(),
        T32_PARK_COUNT
    );
    thread::sleep(Duration::from_millis(250));

    // Saturation barrier identical to t32: 1024 body-free GETs fill the
    // Workers queue (16 active + 1024 queued = 1040 cap); the 1025th probe
    // offer fails and the fill conn's own count>1 shed closes it.
    let mut fill = tcp_connect(port).expect("t34 fill connect");
    let mut blob = String::new();
    for i in 0..T32_FILL_QUEUE {
        let _ = write!(
            blob,
            "GET /qa460-t34-fill-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        );
    }
    let _ = write!(
        blob,
        "GET /qa460-t34-fill-probe HTTP/1.1\r\nHost: {host}\r\n\r\n"
    );
    fill.write_all(blob.as_bytes())
        .expect("t34 fill blob write");
    let (fill_closed, fill_bytes) = drain_until_closed(&mut fill, Duration::from_secs(8));
    assert!(
        fill_closed,
        "t34: the queue-cap probe must shed and close the fill conn; {} trailing byte(s)",
        fill_bytes.len()
    );
    eprintln!("qa460-t34 fill conn shed after the 1025th probe");
    drop(fill);

    // The lazy A2: pipelined behind park[0]'s held CL:0 ticket POST. Headers
    // only with Content-Length: 4096 and NO body -> lazy EqualReader path.
    let lazy_started = Instant::now();
    let lazy_a2 = format!(
        "POST /api/agents/qa460t340/attach-ticket HTTP/1.1\r\n\
         Host: {host}\r\n\
         Origin: {origin}\r\n\
         Authorization: Bearer {viewer}\r\n\
         Content-Length: {T34_LAZY_LENGTH}\r\n\
         \r\n"
    );
    parks[0]
        .write_all(lazy_a2.as_bytes())
        .expect("t34 lazy A2 write");

    // Fresh idle observers B/C are in flight concurrently with the lazy shed
    // and the A-connection teardown; their 503 latency is the isolation tooth.
    let b_handle = spawn_t34_observer(port, "/qa460-t34-b-observer");
    let c_handle = spawn_t34_observer(port, "/qa460-t34-c-observer");

    let (lazy_closed, lazy_bytes) = drain_until_closed(&mut parks[0], T34_LAZY_SHED_TIMEOUT);
    let lazy_close_latency = lazy_started.elapsed();
    eprintln!(
        "qa460-t34 timing: lazy-A close={}ms closed={lazy_closed} trailing={} bytes",
        lazy_close_latency.as_millis(),
        lazy_bytes.len()
    );
    assert!(
        lazy_closed,
        "t34: the lazy A2 holder conn must be severed by the live relay abort within \
         {T34_LAZY_SHED_TIMEOUT:?}; {} trailing byte(s): {:?}",
        lazy_bytes.len(),
        String::from_utf8_lossy(&lazy_bytes[..lazy_bytes.len().min(200)])
    );
    assert!(
        lazy_close_latency < T34_LAZY_SHED_TIMEOUT,
        "t34: lazy-A teardown latency {lazy_close_latency:?} exceeded the shed deadline"
    );
    assert!(
        !lazy_bytes
            .windows(b"HTTP/1.1 503".len())
            .any(|window| window == b"HTTP/1.1 503"),
        "t34: the lazy shed conn must be severed with NO 503 bytes, got {} byte(s): {:?}",
        lazy_bytes.len(),
        String::from_utf8_lossy(&lazy_bytes[..lazy_bytes.len().min(200)])
    );

    for (label, handle) in [("B", b_handle), ("C", c_handle)] {
        let (status, body, latency) = handle.join().expect("t34 observer thread join");
        let text = String::from_utf8_lossy(&body);
        eprintln!("qa460-t34 observer {label}: status={status} latency={latency:?} body={text}");
        assert_eq!(
            status, 503,
            "t34: unrelated idle conn {label} must receive the busy 503 while the lazy \
             bundle is reaped off-thread"
        );
        assert!(
            text.contains("\"error\":\"busy: too many requests at once\""),
            "t34: observer {label} busy body mismatch: {text}"
        );
        assert!(
            latency < T34_B_LATENCY_CEILING,
            "t34: observer {label} 503 latency {latency:?} exceeds {T34_B_LATENCY_CEILING:?}; \
             the receive loop may be stalled in the inline EqualReader drop"
        );
    }
    eprintln!(
        "qa460-t34 timing: B/C 503 ceiling={:?} lazy-A close={}ms",
        T34_B_LATENCY_CEILING,
        lazy_close_latency.as_millis()
    );

    // The overload + lazy cleanup must leave the serve process healthy and
    // must not miss the relay's 50 ms abort gate or hit a panic boundary.
    assert!(
        h.is_running(),
        "t34: serve exited during the lazy-body shed isolation overload"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t34: serve stderr panic:\n{err_text}"
    );
    assert!(
        !err_text.contains("did not sever"),
        "t34: a lazy/in-flight shed missed its 50 ms abort gate:\n{err_text}"
    );
}

// === R10/R11 acceptance: t35-t37 (Codex R9 FIX contract) ==================

/// Read WS events after the terminal Close until the socket reaches a
/// terminal classification (`Ok(None)` -> `UnexpectedEof`, or a reset/EOF/
/// broken-pipe io error -> its `ErrorKind`). Returns `(terminal_kind,
/// extra_close_count, observed_summary)`; `terminal_kind == None` means the
/// deadline elapsed with no terminal state (the caller fails the assertion).
fn t35_drain_to_terminal(
    ws: &mut WsReader<TcpStream>,
    deadline: Instant,
) -> (Option<ErrorKind>, u64, Vec<String>) {
    ws.set_read_timeout(Duration::from_millis(250));
    let mut extra_closes = 0_u64;
    let mut observed: Vec<String> = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return (None, extra_closes, observed);
        }
        match ws.next_event() {
            Ok(Some(WsEvent::Close(code, reason))) => {
                extra_closes += 1;
                if observed.len() < 8 {
                    observed.push(format!(
                        "Close({code},{})",
                        String::from_utf8_lossy(&reason)
                    ));
                }
            }
            Ok(Some(event)) => {
                if observed.len() < 8 {
                    observed.push(format!("{event:?}"));
                }
            }
            Ok(None) => return (Some(ErrorKind::UnexpectedEof), extra_closes, observed),
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                ) =>
            {
                return (Some(error.kind()), extra_closes, observed);
            }
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                // 250 ms read slice; keep polling until the deadline.
            }
            Err(error) => {
                observed.push(format!("read-error:{error}"));
                return (Some(error.kind()), extra_closes, observed);
            }
        }
    }
}

/// Snapshot the kernel `comm` names of every thread of a serve process via
/// `/proc/<pid>/task/<tid>/comm`. Returns an empty vec when `/proc` is
/// unavailable; the t37 peak assertion then fails loudly.
fn proc_thread_comms(pid: u32) -> Vec<String> {
    let task_dir = format!("/proc/{pid}/task");
    let Ok(entries) = fs::read_dir(&task_dir) else {
        return Vec::new();
    };
    let mut comms = Vec::new();
    for entry in entries.flatten() {
        let comm_path = entry.path().join("comm");
        if let Ok(comm) = fs::read_to_string(&comm_path) {
            comms.push(comm.trim().to_owned());
        }
    }
    comms
}

/// One t36 handoff-wave session: raw upgrade with a fresh ticket, then the
/// full ordered contract (ready Text with the fake's 120x40 resize, the
/// t36 binary marker, the scripted terminal Close with the exact reason,
/// client Close echo, clean EOF). Returns the session wall time or a
/// human-readable failure; never panics so the wave can report all errors.
fn t36_handoff_session(
    port: u16,
    origin: &str,
    address: &str,
    ticket: &str,
) -> Result<Duration, String> {
    let started = Instant::now();
    let mut stream = tcp_connect(port).map_err(|error| format!("connect: {error}"))?;
    stream
        .set_nodelay(true)
        .map_err(|error| format!("nodelay: {error}"))?;
    let upgrade = upgrade_request_bytes(
        port,
        address,
        Some(ticket),
        RFC_KEY,
        origin,
        None,
        "1.1",
        &[],
    );
    stream
        .write_all(&upgrade)
        .map_err(|error| format!("upgrade write: {error}"))?;
    stream
        .flush()
        .map_err(|error| format!("upgrade flush: {error}"))?;
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader).map_err(|error| format!("response head: {error}"))?;
    if head.status != 101 {
        let body = read_body(&mut reader, &head);
        return Err(format!(
            "upgrade status {} body={}",
            head.status,
            String::from_utf8_lossy(&body)
        ));
    }
    if head.header("sec-websocket-accept") != Some(RFC_ACCEPT) {
        return Err("RFC 6455 accept mismatch".to_owned());
    }
    let mut ws = WsReader::from_buf(reader, head);
    ws.set_read_timeout(T36_SESSION_TIMEOUT);

    let ready = ws
        .next_event()
        .map_err(|error| format!("ready read: {error}"))?
        .ok_or_else(|| "ready arrived at EOF".to_owned())?;
    match ready {
        WsEvent::Message(OP_TEXT, payload) => {
            let text = String::from_utf8_lossy(&payload);
            if !text.contains("\"type\":\"ready\"")
                || !text.contains("\"mode\":\"observe\"")
                || !text.contains("\"cols\":120")
                || !text.contains("\"rows\":40")
            {
                return Err(format!("ready contract mismatch: {text}"));
            }
        }
        other => return Err(format!("expected ready Text, got {other:?}")),
    }

    let marker = match ws
        .next_event()
        .map_err(|error| format!("marker read: {error}"))?
    {
        Some(WsEvent::Message(OP_BINARY, payload)) => payload,
        other => return Err(format!("expected binary marker, got {other:?}")),
    };
    if marker != T36_DATA_MARKER {
        return Err(format!(
            "DATA marker mismatch: {:?}",
            String::from_utf8_lossy(&marker)
        ));
    }

    let close = ws
        .next_event()
        .map_err(|error| format!("terminal Close read: {error}"))?
        .ok_or_else(|| "terminal Close arrived at EOF".to_owned())?;
    let (code, reason) = match close {
        WsEvent::Close(code, reason) => (code, reason),
        other => return Err(format!("expected terminal Close, got {other:?}")),
    };
    if code != 1000 || reason.as_slice() != T36_CLOSE_REASON {
        return Err(format!(
            "terminal Close mismatch code={code} reason={:?}",
            String::from_utf8_lossy(&reason)
        ));
    }

    // Echo the Close and require the clean Close-then-FIN shape.
    ws.send_close(1000)
        .map_err(|error| format!("Close echo write: {error}"))?;
    let trailing = ws
        .read_eof(Duration::from_secs(10))
        .map_err(|error| format!("EOF after echo: {error}"))?;
    if !trailing.is_empty() {
        return Err(format!(
            "{} trailing byte(s) after clean EOF",
            trailing.len()
        ));
    }
    Ok(started.elapsed())
}

/// t36 Phase A backdrop: the exact t32 pipelined-overload topology on a
/// private harness — 16 T32Park holders pin every `serve-request` worker with
/// a live `InFlightGuard`; a 1024-GET fill blob plus the 1025th probe forms
/// the queue-saturation barrier; six parked conns receive pipelined
/// count>1 excess A2s that must be shed with zero 503 bytes and O(1)
/// latency; one fresh observer gets the exact busy 503 inside the ceiling.
/// This exercises the shared `ConnectionInFlight` predicate and guard
/// lifetime that the R10 F4 handoff fix spans; the harness is dropped (and
/// SIGKILLed) before Phase B starts.
fn t36_overload_backdrop() {
    let mut h = Harness::start("t36-backdrop", ScriptKind::T32Park, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let viewer = h.viewer.clone();

    h.fake.arm_t32_park();
    let mut parks: Vec<TcpStream> = Vec::with_capacity(T32_PARK_COUNT);
    for i in 0..T32_PARK_COUNT {
        let address = format!("qa460t36a{i}");
        let mut stream = tcp_connect(port).expect("t36-A holder connect");
        let holder = format!(
            "POST /api/agents/{address}/attach-ticket HTTP/1.1\r\n\
             Host: {host}\r\n\
             Origin: {origin}\r\n\
             Authorization: Bearer {viewer}\r\n\
             Content-Length: 0\r\n\
             \r\n"
        );
        stream
            .write_all(holder.as_bytes())
            .expect("t36-A holder POST write");
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("t36-A holder read timeout");
        parks.push(stream);
    }
    // R10 QA hardening of the park barrier (setup synchronization for phase
    // A, not an acceptance assertion of its own). In the unique cold first
    // matrix round — the CLI/Host cargo builds had just finished under shared
    // target/cargo locks — this barrier observed 14/16 at the 25 s deadline
    // with no fake/serve panic, no thread-spawn failure and no resource
    // pressure; the mechanism-identical t32/t37 16-park barriers in the same
    // process and every later full run reached 16/16. Widen the bounded
    // window for a slow cold burst, emit progress, and on failure attach the
    // fake/serve counters plus the serve stderr tail so any genuine stall
    // localizes immediately instead of being lost to the per-test evidence
    // tag overwrite on Drop. The exact 16-park requirement is unchanged.
    let park_deadline = Instant::now() + Duration::from_secs(45);
    let mut park_progress_at = Instant::now();
    let parked_total = loop {
        let count = h.fake.parked_count();
        if count >= T32_PARK_COUNT as u64 {
            break count;
        }
        if Instant::now() >= park_deadline {
            break count;
        }
        if park_progress_at.elapsed() >= Duration::from_secs(5) {
            eprintln!(
                "qa460-t36 phase A park barrier progress: parked={count}/{T32_PARK_COUNT} \
                 hellos={} framed={} serve_running={}",
                h.fake.hello_count(),
                h.fake.framed_count(),
                h.is_running()
            );
            park_progress_at = Instant::now();
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        parked_total >= T32_PARK_COUNT as u64,
        "t36-A: only {parked_total}/{T32_PARK_COUNT} holder herdr connections parked; \
         fake hellos={} framed={} rpc={} serve_running={} serve.err tail:\n{}",
        h.fake.hello_count(),
        h.fake.framed_count(),
        h.fake.rpc_count(),
        h.is_running(),
        h.err_text()
    );
    thread::sleep(Duration::from_millis(250));

    let mut fill = tcp_connect(port).expect("t36-A fill connect");
    let mut blob = String::new();
    for i in 0..T32_FILL_QUEUE {
        let _ = write!(
            blob,
            "GET /qa460-t36-fill-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        );
    }
    let _ = write!(
        blob,
        "GET /qa460-t36-fill-probe HTTP/1.1\r\nHost: {host}\r\n\r\n"
    );
    fill.write_all(blob.as_bytes())
        .expect("t36-A fill blob write");
    let (fill_closed, fill_bytes) = drain_until_closed(&mut fill, Duration::from_secs(8));
    assert!(
        fill_closed,
        "t36-A: queue-cap probe did not close the fill conn; {} trailing bytes",
        fill_bytes.len()
    );
    drop(fill);

    let b_handle = spawn_t34_observer(port, "/qa460-t36-b-observer");

    for (i, park) in parks.iter_mut().enumerate().take(T32_A_EXCESS) {
        let started = Instant::now();
        let a2 = format!("GET /qa460-t36-a2-excess-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n");
        park.write_all(a2.as_bytes())
            .unwrap_or_else(|error| panic!("t36-A A{i} A2 write failed: {error}"));
        let (closed, bytes) = drain_until_closed(park, T32_SHED_TIMEOUT);
        let latency = started.elapsed();
        assert!(
            closed,
            "t36-A: holder A{i} was not shed; {} trailing bytes: {:?}",
            bytes.len(),
            String::from_utf8_lossy(&bytes[..bytes.len().min(200)])
        );
        assert!(
            !bytes
                .windows(b"HTTP/1.1 503".len())
                .any(|window| window == b"HTTP/1.1 503"),
            "t36-A: shed holder A{i} must carry no 503 bytes"
        );
        assert!(
            latency < T32_B_LATENCY_CEILING,
            "t36-A: A{i} shed latency {latency:?} exceeded the O(1) ceiling"
        );
    }

    let (b_status, b_body, b_latency) = b_handle.join().expect("t36-A B join");
    let b_text = String::from_utf8_lossy(&b_body);
    eprintln!(
        "qa460-t36 phase A observer B: status={b_status} latency={b_latency:?} body={b_text}"
    );
    assert_eq!(b_status, 503, "t36-A: observer B must receive 503");
    assert!(
        b_text.contains("\"error\":\"busy: too many requests at once\""),
        "t36-A: B busy body mismatch: {b_text}"
    );
    assert!(
        b_latency < T32_B_LATENCY_CEILING,
        "t36-A: B 503 latency {b_latency:?} exceeded the ceiling"
    );

    assert!(
        h.is_running(),
        "t36-A: serve exited during the overload backdrop"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t36-A: serve stderr panic:\n{err_text}"
    );
    assert!(
        !err_text.contains("did not sever"),
        "t36-A: an in-flight shed missed its 50 ms abort gate:\n{err_text}"
    );
    eprintln!(
        "qa460-t36 phase A backdrop PASS: {T32_PARK_COUNT} parks + {T32_FILL_QUEUE} fill \
         barrier + {T32_A_EXCESS} count>1 sheds + B 503"
    );
    // `h` drops at return: SIGKILL, evidence dump, per-test dir removal.
}

/// t35 (R10 F3 / Codex R9 P2-3, mandated R10 acceptance): principal-deadline
/// precedence over the close-grace early return. A real `--ttl 6s` viewer
/// token is minted; the test decodes its whole-second `exp` (the exact
/// `StreamDeadline::WallClock { expires_at_ms }` the serve derives) and
/// commands the scripted fake's terminal WIRE_CLOSE at wall `D - 1700 ms`
/// through a process-global wall target the fake polls on CLOCK_REALTIME.
/// The Close therefore reaches the client ~1.7 s before D while the 2 s
/// CLOSE_GRACE would only elapse ~300 ms AFTER D — there is no checkpoint
/// where grace is elapsed but the deadline is not. The client sends no Close
/// echo; the R10 unified `close_checkpoint` must route the deadline arm
/// through `expire_session` (`SO_LINGER=0` + drop) and the client must
/// observe a specific `ConnectionReset`, the exact expiry marker in
/// serve.err, a Close->reset interval spanning the deadline wait, and zero
/// extra Close frames. A fresh 1 h viewer + ticket proves the process stays
/// healthy. This is the deterministic end-to-end R10/R11 contract; the
/// double-expiry table branch itself is covered by the Author
/// `r10_close_checkpoint_principal_precedence_table` unit test.
#[test]
fn qa460_t35_r10_principal_deadline_precedence_close_grace_reset() {
    let mut h = Harness::start_with_ttl(
        "t35-deadline-prec",
        ScriptKind::R10DeadlineClose,
        Vec::new(),
        T35_VIEWER_TTL,
    );
    let port = h.port;
    let origin = h.origin();
    let deadline_ms = viewer_token_expiry_ms(&h.viewer);
    let close_lead_ms =
        i64::try_from(T35_CLOSE_LEAD.as_millis()).expect("t35: close lead millis fits i64");
    let close_target_ms = u64::try_from(
        deadline_ms
            .checked_sub(close_lead_ms)
            .expect("t35: close target wall millis stays positive"),
    )
    .expect("t35: close target wall millis fits u64");
    T35_CLOSE_TARGET_WALL_MS.store(close_target_ms, Ordering::Release);
    eprintln!(
        "qa460-t35 schedule: token_expiry_wall_ms={deadline_ms} close_target_wall_ms={close_target_ms} \
         close_lead={}ms",
        T35_CLOSE_LEAD.as_millis()
    );

    let ticket = h.mint_ticket("qa460t35");
    let mut stream = tcp_connect(port).expect("t35 connect");
    stream.set_nodelay(true).expect("t35 TCP_NODELAY");
    let upgrade = upgrade_request_bytes(
        port,
        "qa460t35",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    stream.write_all(&upgrade).expect("t35 write upgrade");
    stream.flush().expect("t35 flush upgrade");
    let mut reader = BufReader::new(stream);
    let head = read_http_head(&mut reader).expect("t35 read 101 head");
    assert_eq!(
        head.status, 101,
        "t35 upgrade must succeed, got status {}",
        head.status
    );
    assert_eq!(
        head.header("sec-websocket-accept"),
        Some(RFC_ACCEPT),
        "t35 RFC 6455 accept mismatch"
    );
    let mut ws = WsReader::from_buf(reader, head);
    ws.set_read_timeout(Duration::from_secs(20));

    let ready = expect_event(&mut ws, Duration::from_secs(20), "t35 ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("t35 expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"type\":\"ready\"")
            && ready_text.contains("\"mode\":\"observe\"")
            && ready_text.contains("\"cols\":120")
            && ready_text.contains("\"rows\":40"),
        "t35 ready contract mismatch: {ready_text}"
    );

    let marker = expect_binary(&mut ws, Duration::from_secs(15), "t35 DATA marker");
    assert_eq!(
        marker.as_slice(),
        T35_DATA_MARKER,
        "t35 DATA marker order/bytes mismatch"
    );

    // The gated terminal Close is scripted at wall D - T35_CLOSE_LEAD.
    let close_event = expect_event(&mut ws, Duration::from_secs(15), "t35 terminal Close");
    let (close_code, close_reason) = match close_event {
        WsEvent::Close(code, reason) => (code, reason),
        other => panic!("t35 expected terminal Close, got {other:?}"),
    };
    let t_close = Instant::now();
    let wall_close_ms = i64::try_from(wall_now_ms()).expect("t35: wall epoch millis fits i64");
    assert_eq!(close_code, 1000, "t35 terminal Close code must be 1000");
    assert_eq!(
        close_reason.as_slice(),
        T35_CLOSE_REASON,
        "t35 terminal Close reason bytes mismatch"
    );
    let close_lead_observed = deadline_ms - wall_close_ms;
    eprintln!(
        "qa460-t35 Close received: wall lead vs deadline={close_lead_observed}ms \
         (designed lead={}ms)",
        T35_CLOSE_LEAD.as_millis()
    );
    assert!(
        (800..=3_000).contains(&close_lead_observed),
        "t35: Close arrived {close_lead_observed}ms before the token deadline, outside the \
         designed ~{}ms alignment",
        T35_CLOSE_LEAD.as_millis()
    );

    // No Close echo: the session must wait for the principal deadline and take
    // the R10 ExpirePrincipal -> SO_LINGER=0 RST arm.
    let terminal_deadline = Instant::now() + T35_TERMINAL_WAIT;
    let (terminal_kind, extra_closes, observed) = t35_drain_to_terminal(&mut ws, terminal_deadline);
    let close_to_terminal = Instant::now().saturating_duration_since(t_close);
    let wall_reset_ms = i64::try_from(wall_now_ms()).expect("t35: wall epoch millis fits i64");
    let reset_offset = wall_reset_ms - deadline_ms;
    eprintln!(
        "qa460-t35 terminal: kind={terminal_kind:?} close->terminal={}ms \
         reset_wall_offset_vs_deadline={reset_offset}ms extra_closes={extra_closes} \
         observed={observed:?}",
        close_to_terminal.as_millis()
    );
    assert_eq!(
        terminal_kind,
        Some(ErrorKind::ConnectionReset),
        "t35 R10 F3 violation: deadline-expired session did not end with the linger-zero RST \
         (terminal={terminal_kind:?}); extra_closes={extra_closes} observed={observed:?}"
    );
    assert_eq!(
        extra_closes, 0,
        "t35: unexpected extra Close frame(s) after the terminal Close: {observed:?}"
    );
    assert!(
        close_to_terminal >= T35_CLOSE_TO_RESET_FLOOR,
        "t35: Close->reset only {close_to_terminal:?}, below the {T35_CLOSE_TO_RESET_FLOOR:?} \
         deadline-wait floor (teardown fired before the principal deadline?)"
    );
    assert!(
        close_to_terminal <= T35_TERMINAL_WAIT,
        "t35: Close->reset {close_to_terminal:?} exceeded {T35_TERMINAL_WAIT:?}"
    );
    let reset_ceiling_ms = i64::try_from(T35_RESET_AFTER_DEADLINE_CEILING.as_millis())
        .expect("t35: reset ceiling millis fits i64");
    assert!(
        reset_offset >= -1_000 && reset_offset <= reset_ceiling_ms,
        "t35: reset wall offset {reset_offset}ms vs deadline D outside [-1000, {}]ms",
        T35_RESET_AFTER_DEADLINE_CEILING.as_millis()
    );

    assert!(
        wait_until(T35_MARKER_WAIT, || h.err_text().contains(T35_EXPIRY_MARKER)),
        "t35: serve.err never contained the expiry marker {T35_EXPIRY_MARKER:?}:\n{}",
        h.err_text()
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t35: serve stderr panic:\n{err_text}"
    );
    assert!(
        h.is_running(),
        "t35: serve exited after the deadline-reset session"
    );

    let fresh_viewer = h.mint_viewer_token_ttl("1h");
    let health_ticket = h.mint_ticket_with_token("qa460t35-health", &fresh_viewer);
    assert_eq!(
        health_ticket.len(),
        43,
        "t35: health ticket must be a full 43-char token"
    );
    eprintln!("qa460-t35 PASS: deadline-first checkpoint + linger-zero RST contract verified");
}

/// t36 (R10 F4 / Codex R9 P2-4, mandated R10 acceptance): the
/// `handle_stream` -> `serve-attach` handoff must keep the receive-loop
/// `InFlightGuard` count alive until the session thread owns the
/// `GuardedRequest`/writer, so the `ConnectionInFlight.count(conn_id) > 1`
/// shed predicate stays correct across the handoff. Phase A (`t36_overload_backdrop`)
/// drives the exact pipelined overload topology on a private harness; Phase B
/// runs T36_HANDOFF_SESSIONS real ticket->WS sessions through the handoff
/// wave on a fresh `R10Handoff` harness. Loopback shares the per-peer slot
/// bucket of 4 (`take_slot(Some(peer.ip()))` -> AttachBusy::Peer), so the
/// wave runs in batches of exactly 4 concurrent sessions; every session must
/// complete ready -> marker -> Close(reason) -> echo -> clean EOF, the wave
/// must finish inside the join ceiling, and the serve must show no panic or
/// attach-thread spawn failure plus a healthy follow-up ticket.
#[test]
fn qa460_t36_r10_handle_stream_handoff_inflight_wave_isolation() {
    t36_overload_backdrop();

    let mut h = Harness::start("t36-handoff-wave", ScriptKind::R10Handoff, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let wave_started = Instant::now();
    let mut durations: Vec<Duration> = Vec::with_capacity(T36_HANDOFF_SESSIONS);
    let mut failures: Vec<String> = Vec::new();
    let mut index = 0_usize;
    while index < T36_HANDOFF_SESSIONS {
        let batch = T36_BATCH_SIZE.min(T36_HANDOFF_SESSIONS - index);
        let mut tickets = Vec::with_capacity(batch);
        for offset in 0..batch {
            let i = index + offset;
            tickets.push(h.mint_ticket(&format!("qa460t36w{i}")));
        }
        let mut handles = Vec::with_capacity(batch);
        for (offset, ticket) in tickets.into_iter().enumerate() {
            let i = index + offset;
            let origin = origin.clone();
            handles.push(thread::spawn(move || {
                t36_handoff_session(port, &origin, &format!("qa460t36w{i}"), &ticket)
            }));
        }
        for handle in handles {
            match handle.join().expect("t36 session thread join") {
                Ok(elapsed) => durations.push(elapsed),
                Err(report) => failures.push(report),
            }
        }
        index += batch;
        // Give the server a moment to drop the SessionGuard/ActiveSession and
        // release the per-peer slot bucket before the next batch of four.
        thread::sleep(Duration::from_millis(150));
    }
    let wave_elapsed = wave_started.elapsed();

    let mut millis: Vec<u128> = durations.iter().map(Duration::as_millis).collect();
    millis.sort_unstable();
    let min_ms = millis.first().copied().unwrap_or(0);
    let median_ms = millis.get(millis.len() / 2).copied().unwrap_or(0);
    let max_ms = millis.last().copied().unwrap_or(0);
    eprintln!(
        "qa460-t36 phase B wave: {} sessions ok in {wave_elapsed:?}; per-session ms min/median/max=\
         {min_ms}/{median_ms}/{max_ms}",
        durations.len()
    );
    assert!(
        failures.is_empty(),
        "t36 handoff wave had {} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(
        durations.len(),
        T36_HANDOFF_SESSIONS,
        "t36: expected {T36_HANDOFF_SESSIONS} completed sessions"
    );
    assert!(
        wave_elapsed < T36_WAVE_JOIN_TIMEOUT,
        "t36: handoff wave took {wave_elapsed:?}, exceeding {T36_WAVE_JOIN_TIMEOUT:?}"
    );

    assert!(
        h.is_running(),
        "t36 phase B: serve exited during the handoff wave"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t36 phase B: serve stderr panic:\n{err_text}"
    );
    assert!(
        !err_text.contains("no thread for an attach session"),
        "t36: attach session thread spawn failure in serve.err:\n{err_text}"
    );
    let health_ticket = h.mint_ticket("qa460t36-health");
    assert_eq!(
        health_ticket.len(),
        43,
        "t36: health ticket after the handoff wave"
    );
    eprintln!(
        "qa460-t36 PASS: overload backdrop + {T36_HANDOFF_SESSIONS} handoff sessions (batches of 4)"
    );
}

/// t37 (R10 P2-1/P2-2 + P1, mandated R10 acceptance): the capped bounded
/// `ShedReaper` under a 16-conn lazy-body flood on the t32 saturation
/// backdrop. All 16 T32Park holder conns receive a headers-only
/// `Content-Length: 65536` lazy A2 (no body bytes -> `EqualReader` lazy
/// path); a `/proc` sampler records the peak number of live
/// `serve-shed-*` threads, which must stay within the R10 cap of 4 (and at
/// least one reaper must exist); four fresh observers concurrently must
/// each receive the exact queue-busy 503 within 3 s; every lazy holder conn
/// must be severed within 8 s with zero 503 bytes and no missed abort gate.
/// Finally SIGTERM must enter the drain path and yield exit 0 inside the
/// production unit's 20 s `TimeoutStopSec` budget even though up to 16 park
/// workers are still blocked in the scripted herdr handshake (their 10 s
/// `open_attach` CALL_LIMIT sits inside the 10 s drain GRACE, so the ordered
/// Workers close joins them at ~9.4 s in calibration; a past-deadline detach
/// under extreme load is the other bounded outcome and is recorded as
/// telemetry). The detach/eviction/spawn-failure markers are recorded. The
/// 64-entry queue eviction and the reaper spawn-failure fallback are not
/// black-box injectable through the real abort-sever path; those branches
/// are covered by the Author R10 unit teeth (scope noted in the verdict).
#[test]
fn qa460_t37_r10_capped_shed_pool_flood_bounded_sigterm_shutdown() {
    let mut h = Harness::start("t37-shed-flood-shutdown", ScriptKind::T32Park, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let viewer = h.viewer.clone();
    let serve_pid = h.child.id();

    // /proc thread-name sampler covering the flood + post-flood steady
    // state + teardown window. It records the peak shed count (cap tooth),
    // the full comms snapshot at the peak, the LAST snapshot (existence
    // tooth for the persistent reaper), and how many samples saw >=1
    // shed thread (a single transient spawn cannot fake the steady state).
    let sample_stop = Arc::new(AtomicBool::new(false));
    let sample_stop_w = Arc::clone(&sample_stop);
    let sampler = thread::spawn(move || -> (usize, Vec<String>, Vec<String>, u64, u64) {
        let mut peak = 0_usize;
        let mut peak_comms: Vec<String> = Vec::new();
        let mut last_comms: Vec<String> = Vec::new();
        let mut sample_count = 0_u64;
        let mut shed_samples = 0_u64;
        while !sample_stop_w.load(Ordering::Relaxed) {
            let comms = proc_thread_comms(serve_pid);
            sample_count += 1;
            let shed = comms
                .iter()
                .filter(|comm| comm.starts_with("serve-shed-"))
                .count();
            if shed > 0 {
                shed_samples += 1;
            }
            if shed > peak {
                peak = shed;
                peak_comms = comms.clone();
            }
            last_comms = comms;
            thread::sleep(T37_SAMPLE_INTERVAL);
        }
        (peak, peak_comms, last_comms, sample_count, shed_samples)
    });

    h.fake.arm_t32_park();
    let mut parks: Vec<TcpStream> = Vec::with_capacity(T37_FLOOD_CONNS);
    for i in 0..T37_FLOOD_CONNS {
        parks.push(storm_holder_a1(
            port, &host, &origin, &viewer, "qa460t37", i,
        ));
    }

    // R15 hardened park barrier (R14 rep06 red: 15/16 after the bare 25 s
    // wait under the coordinator cleanroom contention window). Deadline
    // 25 s -> 45 s aligned with t39; the `parked >= 16` threshold is
    // unchanged. Progress and the failure panic carry the parked-terminal
    // roster, fake counters, /proc comms and capped serve log tails so a
    // recurrence is self-classifying instead of being overwritten by the
    // next same-tag evidence run.
    let park_deadline = Instant::now() + T37_PARK_BARRIER_TIMEOUT;
    let mut park_progress_at = Instant::now();
    let parked_total = loop {
        let count = h.fake.parked_count();
        if count >= T37_FLOOD_CONNS as u64 {
            break count;
        }
        if Instant::now() >= park_deadline {
            break count;
        }
        if park_progress_at.elapsed() >= STORM_BARRIER_PROGRESS {
            eprintln!(
                "qa460-t37 park barrier progress: parked={count}/{T37_FLOOD_CONNS} \
                 holders={T37_FLOOD_CONNS} [{}]",
                storm_barrier_diag(serve_pid, &h.fake)
            );
            park_progress_at = Instant::now();
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        parked_total >= T37_FLOOD_CONNS as u64,
        "t37: only {parked_total}/{T37_FLOOD_CONNS} holder herdr connections parked \
         within {T37_PARK_BARRIER_TIMEOUT:?}; barrier diag: {}\nserve.err tail:\n{}\nserve.out tail:\n{}",
        storm_barrier_diag(serve_pid, &h.fake),
        tail_chars(&h.err_text(), 6000),
        tail_chars(&h.out_text(), 2000)
    );
    eprintln!(
        "qa460-t37 park rendezvous OK: {} [{}]",
        h.fake.parked_terminals_snapshot().join(", "),
        storm_barrier_diag(serve_pid, &h.fake)
    );
    // Retain the calibrated 250 ms settle after the 16-park rendezvous so
    // the receive loop has settled the holder A1 guards before the fill.
    thread::sleep(Duration::from_millis(250));

    // Saturation barrier identical to t32/t34.
    let mut fill = tcp_connect(port).expect("t37 fill connect");
    let mut blob = String::new();
    for i in 0..T32_FILL_QUEUE {
        let _ = write!(
            blob,
            "GET /qa460-t37-fill-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        );
    }
    let _ = write!(
        blob,
        "GET /qa460-t37-fill-probe HTTP/1.1\r\nHost: {host}\r\n\r\n"
    );
    fill.write_all(blob.as_bytes())
        .expect("t37 fill blob write");
    let (fill_closed, fill_bytes) = drain_until_closed(&mut fill, Duration::from_secs(8));
    assert!(
        fill_closed,
        "t37: queue-cap probe did not close the fill conn; {} trailing bytes",
        fill_bytes.len()
    );
    drop(fill);

    // Four observers are in flight BEFORE the lazy flood so they sample the
    // whole overload window; BUSY_REFUSERS=4 answers them on dedicated threads.
    let observer_paths: [&'static str; T37_OBSERVER_COUNT] = [
        "/qa460-t37-observer-0",
        "/qa460-t37-observer-1",
        "/qa460-t37-observer-2",
        "/qa460-t37-observer-3",
    ];
    let observers: Vec<_> = observer_paths
        .iter()
        .map(|path| spawn_t34_observer(port, path))
        .collect();

    // Fire the headers-only CL:64KiB lazy A2 at every parked holder.
    let flood_started = Instant::now();
    for (i, park) in parks.iter_mut().enumerate() {
        let lazy_a2 = format!(
            "POST /api/agents/qa460t37{i}/attach-ticket HTTP/1.1\r\n\
             Host: {host}\r\n\
             Origin: {origin}\r\n\
             Authorization: Bearer {viewer}\r\n\
             Content-Length: {T37_LAZY_LENGTH}\r\n\
             \r\n"
        );
        park.write_all(lazy_a2.as_bytes())
            .unwrap_or_else(|error| panic!("t37 lazy A2 on park {i} write failed: {error}"));
    }

    // Drain the 16 holder conns concurrently (the shed decisions are
    // serialized on the receive loop; the RST arrivals are independent).
    let mut drain_handles = Vec::with_capacity(T37_FLOOD_CONNS);
    for (i, mut park) in parks.into_iter().enumerate() {
        drain_handles.push(thread::spawn(move || {
            let started = Instant::now();
            let (closed, bytes) = drain_until_closed(&mut park, T37_LAZY_SHED_TIMEOUT);
            (i, closed, bytes.len(), started.elapsed(), bytes)
        }));
    }
    let mut drain_reports = Vec::with_capacity(T37_FLOOD_CONNS);
    for handle in drain_handles {
        drain_reports.push(handle.join().expect("t37 drain thread join"));
    }
    let flood_elapsed = flood_started.elapsed();

    // Keep the sampler running through a deterministic post-flood settle so
    // it observes the persistent reaper worker(s) after the 5 ms burst.
    thread::sleep(T37_POST_FLOOD_SETTLE);
    sample_stop.store(true, Ordering::Release);
    let (peak_shed_threads, peak_comms, last_comms, sample_count, shed_samples) =
        sampler.join().expect("t37 /proc sampler join");

    // Direct main-thread steady-state snapshot: the first severed lazy item
    // must have spawned at least one `serve-shed-N` worker that is still
    // alive (it only exits at pool close during SIGTERM), and the pool cap
    // must hold. This is the deterministic existence/cap tooth; the sampler
    // peak adds dense-window telemetry and the shed_samples ratio proves the
    // thread persisted across many cadence ticks rather than flashing once.
    let steady_comms = proc_thread_comms(serve_pid);
    let steady_shed = steady_comms
        .iter()
        .filter(|comm| comm.starts_with("serve-shed-"))
        .count();
    let steady_busy = steady_comms
        .iter()
        .filter(|comm| comm.starts_with("serve-busy"))
        .count();
    eprintln!(
        "qa460-t37 steady /proc snapshot: serve-shed={steady_shed} serve-busy={steady_busy} \
         comms={steady_comms:?}"
    );

    let mut max_close_latency = Duration::ZERO;
    for (i, closed, byte_len, latency, bytes) in &drain_reports {
        max_close_latency = max_close_latency.max(*latency);
        eprintln!(
            "qa460-t37 park {i}: closed={closed} bytes={byte_len} close_latency={}ms",
            latency.as_millis()
        );
        assert!(
            *closed,
            "t37: lazy flood park {i} was not severed within {T37_LAZY_SHED_TIMEOUT:?}; \
             bytes={byte_len}B preview={:?}; barrier diag: {}",
            lossy_preview(bytes, 4096),
            storm_barrier_diag(serve_pid, &h.fake)
        );
        assert!(
            *latency < T37_LAZY_SHED_TIMEOUT,
            "t37: park {i} teardown latency {latency:?} exceeded the shed ceiling"
        );
        assert!(
            !bytes
                .windows(b"HTTP/1.1 503".len())
                .any(|window| window == b"HTTP/1.1 503"),
            "t37: park {i} carried HTTP 503 bytes during the lazy shed; bytes={}B \
             preview={:?}; barrier diag: {}",
            bytes.len(),
            lossy_preview(bytes, 4096),
            storm_barrier_diag(serve_pid, &h.fake)
        );
    }
    eprintln!(
        "qa460-t37 flood: {T37_FLOOD_CONNS} lazy conns drained in {flood_elapsed:?} \
         (max per-conn {max_close_latency:?}); sampler samples={sample_count} \
         shed-visible samples={shed_samples}; peak serve-shed threads={peak_shed_threads}; \
         last sampler comms={last_comms:?}"
    );
    assert!(
        (1..=T37_MAX_SHED_THREADS).contains(&steady_shed),
        "t37: post-flood steady-state serve-shed thread count {steady_shed} outside \
         1..={T37_MAX_SHED_THREADS} (R10 ShedReaper spawn/persist contract); \
         steady comms={steady_comms:?}; sampler peak={peak_shed_threads} last={last_comms:?}"
    );
    assert!(
        steady_shed <= T37_MAX_SHED_THREADS,
        "t37: steady serve-shed count {steady_shed} exceeded SHED_REAPERS={T37_MAX_SHED_THREADS}"
    );
    assert!(
        (1..=T37_MAX_SHED_THREADS).contains(&peak_shed_threads),
        "t37: sampler peak live serve-shed thread count {peak_shed_threads} outside \
         1..={T37_MAX_SHED_THREADS} (R10 SHED_REAPERS cap); peak comms={peak_comms:?}; \
         last comms={last_comms:?}"
    );
    assert!(
        shed_samples >= 5,
        "t37: serve-shed threads were visible in only {shed_samples}/{sample_count} samples; \
         the reaper must persist across the post-flood settle; last comms={last_comms:?}"
    );

    for (idx, handle) in observers.into_iter().enumerate() {
        let (status, body, latency) = handle.join().expect("t37 observer join");
        let text = String::from_utf8_lossy(&body);
        eprintln!("qa460-t37 observer {idx}: status={status} latency={latency:?} body={text}");
        assert_eq!(status, 503, "t37: observer {idx} must receive the busy 503");
        assert!(
            text.contains("\"error\":\"busy: too many requests at once\""),
            "t37: observer {idx} busy body mismatch: {text}"
        );
        assert!(
            latency < T37_OBSERVER_LATENCY_CEILING,
            "t37: observer {idx} 503 latency {latency:?} exceeded {T37_OBSERVER_LATENCY_CEILING:?}; \
             the receive loop may be stalled in lazy cleanup"
        );
    }

    assert!(h.is_running(), "t37: serve exited during the shed flood");
    let err_before_shutdown = h.err_text();
    assert!(
        !err_before_shutdown.contains("panicked"),
        "t37: serve stderr panic during flood:\n{err_before_shutdown}"
    );
    assert!(
        !err_before_shutdown.contains("did not sever"),
        "t37: a lazy shed missed its 50 ms abort gate:\n{err_before_shutdown}"
    );

    // Bounded SIGTERM shutdown with 16 park workers still blocked in the
    // scripted herdr handshake. Their `HerdrAttachStream::open` CALL_LIMIT is
    // 10 s from open start; the drain's GRACE is STATEMENT_TIMEOUT = 10 s, so
    // the ordered Workers close waits for the open timeouts and joins the
    // workers cleanly (observed ~9.4 s). Under matrix load the past-deadline
    // detach markers are a legitimate alternative bounded outcome, so they
    // are telemetry only; the hard teeth are exit 0, the 20 s stop budget,
    // and the unconditional drain-path markers.
    let shutdown_started = Instant::now();
    h.send_sigterm();
    let exit = h.wait_exit(T37_SHUTDOWN_TIMEOUT);
    let shutdown_elapsed = shutdown_started.elapsed();
    eprintln!(
        "qa460-t37 shutdown: exit={exit:?} elapsed={}ms ceiling={:?}",
        shutdown_elapsed.as_millis(),
        T37_SHUTDOWN_TIMEOUT
    );
    let err_final = h.err_text();
    let drain_started = err_final.contains("draining: streams told to come back");
    let drained_exit = err_final.contains("serve: drained; exiting");
    let request_detach =
        err_final.contains("requests still under way past the deadline are left behind");
    let shed_pending_detach = err_final.contains("lazy-body shed cleanups still pending");
    let queue_eviction = err_final.contains("shed queue at 64");
    let reaper_spawn_fail = err_final.contains("no thread for lazy-body shed reaper");
    eprintln!(
        "qa460-t37 shutdown markers: drain_started={drain_started} drained_exit={drained_exit} \
         request_detach={request_detach} shed_pending_detach={shed_pending_detach} \
         queue_eviction={queue_eviction} reaper_spawn_fail={reaper_spawn_fail}"
    );
    assert!(
        drain_started,
        "t37: SIGTERM did not enter the drain path (missing 'draining: streams told to \
         come back' marker):\n{err_final}"
    );
    assert!(
        drained_exit,
        "t37: serve did not reach the ordered 'serve: drained; exiting' path:\n{err_final}"
    );
    assert_eq!(
        exit,
        Some(0),
        "t37: SIGTERM must produce exit code 0 (drain-asked graceful stop), got {exit:?}"
    );
    assert!(
        shutdown_elapsed < T37_SHUTDOWN_TIMEOUT,
        "t37: SIGTERM shutdown took {shutdown_elapsed:?}, exceeding {T37_SHUTDOWN_TIMEOUT:?} \
         (bounded-join regression?)"
    );
    assert!(
        !reaper_spawn_fail,
        "t37: a serve-shed reaper thread failed to spawn:\n{err_final}"
    );
    assert!(
        !err_final.contains("panicked"),
        "t37: serve stderr panic during shutdown:\n{err_final}"
    );
    eprintln!("qa460-t37 PASS: capped shed pool + observer isolation + bounded SIGTERM exit 0");
}

// === t38 (R11 M3): full accept-backlog UDS connect bounded timeout + recovery

/// Minimal real-`spawn serve` guard for t38 whose `HC_SOCKET` points at a
/// test-owned rustix UDS listener with a deliberately saturated accept
/// backlog. The test owns the listener fd and the recovery accept thread
/// (unlike [`Harness`], which binds and drives its own [`FakeHerdr`]). Drop
/// kills the child, archives the serve logs into the per-test evidence dir
/// and removes the shared per-test directory.
struct T38Serve {
    tag: String,
    dir: PathBuf,
    port: u16,
    viewer: String,
    child: Child,
    out_log: PathBuf,
    err_log: PathBuf,
}

impl T38Serve {
    fn start(tag: &str, dir: PathBuf, hc_socket: &Path) -> Self {
        fs::create_dir_all(dir.join("web")).expect("t38 create web dir");
        let master = format!(
            "qa460r3t38master-{}-{}",
            std::process::id(),
            RUN_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let out_log = dir.join("serve.out");
        let err_log = dir.join("serve.err");
        let out_file = fs::File::create(&out_log).expect("t38 create serve.out");
        let err_file = fs::File::create(&err_log).expect("t38 create serve.err");
        let child = Command::new(env!("CARGO_BIN_EXE_spawn"))
            .args([
                "serve",
                "--address",
                "127.0.0.1:0",
                "--web",
                dir.join("web").to_str().expect("utf8 web dir"),
            ])
            .env_clear()
            .env(
                "PATH",
                "/data00/spawn-toolchain/bin:/data00/spawn-toolchain/toolchains/1.95.0-x86_64-unknown-linux-gnu/bin:/usr/local/bin:/usr/bin:/bin",
            )
            .env("HOME", dir.join("home"))
            .env("TMPDIR", dir.join("tmp"))
            .env("XDG_RUNTIME_DIR", dir.join("xdg"))
            .env("SPAWN_SERVE_TOKEN", &master)
            .env("HC_SOCKET", hc_socket)
            .env("RUST_BACKTRACE", "1")
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .spawn()
            .expect("t38 spawn serve");
        let mut child = child;
        let port = wait_serve_ready(&mut child, &out_log, &err_log);
        let viewer = mint_viewer_token_ttl(&master, "1h");
        T38Serve {
            tag: tag.to_string(),
            dir,
            port,
            viewer,
            child,
            out_log,
            err_log,
        }
    }

    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn mint_ticket(&self, address: &str) -> String {
        let reply = RawReq::post(&format!("/api/agents/{address}/attach-ticket"))
            .header("Host", &self.host())
            .header("Origin", &self.origin())
            .bearer(&self.viewer)
            .header("Connection", "close")
            .send(self.port)
            .expect("t38 recovery ticket POST");
        assert_eq!(
            reply.status,
            200,
            "t38 recovery ticket mint for {address} failed: {}",
            reply.text()
        );
        let ticket = extract_json_string(&reply.text(), "ticket").expect("t38 ticket field");
        assert_eq!(ticket.len(), 43, "t38 recovery ticket length: {ticket}");
        ticket
    }

    fn err_text(&self) -> String {
        fs::read_to_string(&self.err_log).unwrap_or_default()
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn send_sigterm(&mut self) {
        let status = Command::new("/bin/kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("t38 send SIGTERM via /bin/kill");
        assert!(status.success(), "t38 kill -TERM failed: {status}");
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn archive_logs(&self) {
        let ev = evidence_dir(&self.tag);
        let _ = fs::copy(&self.out_log, ev.join("serve.out"));
        let _ = fs::copy(&self.err_log, ev.join("serve.err"));
    }
}

impl Drop for T38Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        thread::sleep(Duration::from_millis(150));
        self.archive_logs();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// R12 (Codex High CR R11 P1/F1): create a non-blocking, close-on-exec
/// AF_UNIX stream socket with the same macOS-portable split as the
/// production relay helper `crates/spawn-cli/src/serve/transport.rs::socket`
/// (transport.rs:4047-4067). The pinned rustix 1.1.6 omits
/// `SocketFlags::NONBLOCK` and `SocketFlags::CLOEXEC` on Apple targets, so
/// the unconditional `socket_with(..., NONBLOCK|CLOEXEC, ...)` form used
/// by t38's test-owned listener/prefill sockets would break compilation of
/// the QA test target on macOS exactly as the same flags broke the product
/// connector in `herdr_global.rs:1785`. On Linux/Android the flags are
/// passed to `socket_with`; on every other Unix the socket is created plain
/// and `fcntl_setfd(CLOEXEC)` + `ioctl_fionbio(true)` set the two
/// properties via the kernel calls std uses there. The Linux branch is the
/// one exercised by the R12 matrix; the non-Linux branch mirrors the
/// already-reviewed production helper line-for-line.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn qa460_unix_nonblock_stream() -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType, socket_with};
    Ok(socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn qa460_unix_nonblock_stream() -> std::io::Result<rustix::fd::OwnedFd> {
    use rustix::io::{FdFlags, fcntl_setfd, ioctl_fionbio};
    use rustix::net::{AddressFamily, SocketType, socket};
    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&fd, FdFlags::CLOEXEC)?;
    ioctl_fionbio(&fd, true)?;
    Ok(fd)
}

/// R11 M3 t38 (R12 strengthened): a UDS listener whose accept backlog is
/// full must make the production bounded connect fail at its 10 s deadline
/// with 503 + the exact deadline text (never block indefinitely), and the
/// attach path must recover to a full Ordered WS session once the test
/// resumes accepting. R12: the test sockets use the portable
/// [`qa460_unix_nonblock_stream`] helper and the backlog prefill fills until
/// a real `EAGAIN` (Codex R11 F6), recording the probe count.
#[test]
fn qa460_t38_r11_uds_backlog_bounded_timeout_recovery() {
    use rustix::net::{SocketAddrUnix, accept, bind, connect, listen};

    let tag = "t38-r11-backlog";
    let dir = unique_dir(tag);
    let sock_path = dir.join("t38-backlog.sock");
    let addr = SocketAddrUnix::new(&sock_path).expect("t38 unix socket addr");

    // Listener with a one-slot accept queue and ZERO accepts until phase A
    // has observed the timeout. Mirrors the Author R12 tooth
    // `r12_connect_unix_deadline_full_backlog_times_out`. The socket uses
    // the R12 macOS-portable nonblocking+CLOEXEC helper (Codex R11 P1/F1).
    let listener = qa460_unix_nonblock_stream().expect("t38 listener socket");
    bind(&listener, &addr).expect("t38 bind backlog listener");
    listen(&listener, 1).expect("t38 listen with backlog 1");

    // Prefill the accept queue with live connection(s) until a
    // non-blocking connect reports the queue saturated. With backlog=1
    // and no accepts, Linux queues the first one/two completed UNIX
    // connections (the accept queue admits backlog+1 in practice; R11
    // telemetry pinned prefill_slots=2) and the next connect fails EAGAIN.
    // R12/F6: fill until the kernel reports saturation instead of relying
    // on a fixed prefill count (the Codex R11 F6 finding flagged the
    // product delayed-accept tooth's single prefill + upper-only bound).
    // The saturation probe fd is dropped exactly as in the Author tooth.
    // The 64 iteration safety cap turns a platform where connect never
    // reports saturation into a loud assertion failure instead of an
    // infinite loop.
    // R13/M1 (Codex CR R12 P1; coord QA R13 pre-advice): Darwin/XNU reports
    // a saturated UDS accept queue to a nonblocking connect as
    // ECONNREFUSED (and may also surface EAGAIN), so the non-Linux arm
    // accepts both. The product R14 connector deliberately fails fast on
    // Darwin CONNREFUSED (RpcFailure::ConnectUnreachable; no retry and no
    // 10 s stale-socket wait); this cfg arm only makes the QA prefill
    // rendezvous portable. On linux/android the arm is compiled out and
    // the exact Linux telemetry (prefill_slots=2 eagain_probes=1) is
    // unchanged.
    let mut prefill: Vec<rustix::fd::OwnedFd> = Vec::new();
    let mut eagain_probes = 0_u32;
    let mut saturated = false;
    for _ in 0..64 {
        let client = qa460_unix_nonblock_stream().expect("t38 prefill client socket");
        match connect(&client, &addr) {
            Ok(()) => prefill.push(client),
            Err(rustix::io::Errno::AGAIN) => {
                saturated = true;
                eagain_probes += 1;
                drop(client);
                break;
            }
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            Err(rustix::io::Errno::CONNREFUSED) => {
                saturated = true;
                eagain_probes += 1;
                drop(client);
                break;
            }
            Err(error) => panic!("t38 unexpected prefill connect error: {error}"),
        }
    }
    assert!(
        saturated,
        "t38: a backlog=1 listener with no accepts must saturate via EAGAIN \
         (linux/android) or ECONNREFUSED/EAGAIN (Darwin/other Unix) after \
         {} queued prefill connection(s)",
        prefill.len()
    );
    assert!(
        !prefill.is_empty(),
        "t38: at least one queued prefill connection"
    );
    let prefill_slots = prefill.len();
    eprintln!(
        "qa460-t38 backlog saturated: prefill_slots={prefill_slots} eagain_probes={eagain_probes}"
    );

    // Shared fake-handler counters for the recovery acceptor (the Ordered
    // script only needs records/hellos/framed; the park/armed slots are
    // unused but passed for the shared handler signature).
    let records = Arc::new(Mutex::new(Vec::<RecFrame>::new()));
    let hellos = Arc::new(AtomicU64::new(0));
    let framed = Arc::new(AtomicU64::new(0));
    let rpc_calls = Arc::new(AtomicU64::new(0));
    let parked = Arc::new(AtomicU64::new(0));
    let parked_terminals = Arc::new(Mutex::new(Vec::<String>::new()));
    let r8_close_mark = Arc::new(Mutex::new(None::<Instant>));
    let t32_park_armed = Arc::new(AtomicBool::new(false));
    let drained = Arc::new(AtomicBool::new(false));
    let release_drain = Arc::new(AtomicBool::new(false));
    let accept_stop = Arc::new(AtomicBool::new(false));
    let accepted_total = Arc::new(AtomicU64::new(0));
    let drain_count = Arc::new(AtomicU64::new(0));

    let a_records = Arc::clone(&records);
    let a_hellos = Arc::clone(&hellos);
    let a_framed = Arc::clone(&framed);
    let a_rpc = Arc::clone(&rpc_calls);
    let a_parked = Arc::clone(&parked);
    let a_parked_terminals = Arc::clone(&parked_terminals);
    let a_mark = Arc::clone(&r8_close_mark);
    let a_armed = Arc::clone(&t32_park_armed);
    let a_drained = Arc::clone(&drained);
    let a_release = Arc::clone(&release_drain);
    let a_stop = Arc::clone(&accept_stop);
    let a_accepted = Arc::clone(&accepted_total);
    let a_drain = Arc::clone(&drain_count);

    // Recovery accept thread owns the listener fd. It stays parked until
    // phase A has observed the bounded timeout, then drains the stale queue
    // and dispatches every new connection to the existing Ordered fake.
    let acceptor = thread::Builder::new()
        .name("qa460-t38-recovery-accept".to_string())
        .spawn(move || {
            while !a_release.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
            loop {
                match accept(&listener) {
                    Ok(fd) => {
                        a_drain.fetch_add(1, Ordering::Relaxed);
                        drop(fd);
                    }
                    Err(rustix::io::Errno::AGAIN) => break,
                    Err(error) => {
                        eprintln!("qa460-t38 stale drain accept error: {error}");
                        break;
                    }
                }
            }
            a_drained.store(true, Ordering::Release);
            while !a_stop.load(Ordering::Relaxed) {
                match accept(&listener) {
                    Ok(fd) => {
                        a_accepted.fetch_add(1, Ordering::Relaxed);
                        let conn = CONN_COUNTER.fetch_add(1, Ordering::Relaxed);
                        let stream = UnixStream::from(fd);
                        let h_records = Arc::clone(&a_records);
                        let h_hellos = Arc::clone(&a_hellos);
                        let h_framed = Arc::clone(&a_framed);
                        let h_rpc = Arc::clone(&a_rpc);
                        let h_parked = Arc::clone(&a_parked);
                        let h_parked_terminals = Arc::clone(&a_parked_terminals);
                        let h_mark = Arc::clone(&a_mark);
                        let h_armed = Arc::clone(&a_armed);
                        let handler = thread::Builder::new()
                            .name(format!("qa460-t38-fake-conn-{conn}"))
                            .spawn(move || {
                                handle_fake_conn(
                                    stream,
                                    conn,
                                    &h_records,
                                    &h_hellos,
                                    &h_framed,
                                    &h_rpc,
                                    &h_parked,
                                    &h_parked_terminals,
                                    &h_mark,
                                    &h_armed,
                                    ScriptKind::Ordered,
                                );
                            });
                        if let Err(error) = handler {
                            eprintln!(
                                "qa460-t38 recovery conn {conn} handler thread spawn failed: {error}"
                            );
                        }
                    }
                    Err(rustix::io::Errno::AGAIN) => thread::sleep(Duration::from_millis(10)),
                    Err(error) => {
                        eprintln!("qa460-t38 recovery accept error: {error}");
                        thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        })
        .expect("t38 recovery acceptor thread spawn");

    // Start the real serve against the saturated socket.
    let mut serve = T38Serve::start(tag, dir, &sock_path);
    let port = serve.port;
    let origin = serve.origin();
    let host = serve.host();
    let viewer = serve.viewer.clone();

    // Phase A: the ticket route's pre-flight `open_attach` runs the
    // production 10 s `connect_unix_deadline` against the full backlog.
    // The response must arrive as 503 with the exact deadline text and a
    // wall time at the deadline (not a fast fail, not an indefinite hang).
    let phase_a_started = Instant::now();
    let reply_a = RawReq::post("/api/agents/qa460t38deadline/attach-ticket")
        .header("Host", &host)
        .header("Origin", &origin)
        .bearer(&viewer)
        .header("Connection", "close")
        .send(port)
        .expect("t38 phase-A ticket POST response after the bounded timeout");
    let phase_a_elapsed = phase_a_started.elapsed();
    let body_a = reply_a.text();
    eprintln!(
        "qa460-t38 phase A: status={} elapsed={}ms body={body_a}",
        reply_a.status,
        phase_a_elapsed.as_millis()
    );
    assert_eq!(
        reply_a.status, 503,
        "t38 phase A expected 503, got {} body={body_a}",
        reply_a.status
    );
    assert!(
        body_a.contains("unix connect deadline elapsed"),
        "t38 phase A body missing the exact deadline text: {body_a}"
    );
    // The ticket pre-flight order is `check_observe_allowed` ->
    // `HerdrGlobalClient::call_rpc("terminal.get", CALL_LIMIT)` FIRST; its
    // `call_rpc_raw` connect uses the same R12 `connect_unix_deadline` and
    // formats the context as `herdr-core terminal.get connect <socket>: ...`.
    // The later `HerdrAttachStream::open` uses the identical connector with
    // the `herdr-core terminal.attach stream` context and is exercised
    // successfully in phase B recovery.
    assert!(
        body_a.contains("herdr-core terminal.get connect"),
        "t38 phase A body missing the terminal.get bounded-connect context: {body_a}"
    );
    assert!(
        phase_a_elapsed >= T38_DEADLINE_FLOOR,
        "t38 phase A returned in {phase_a_elapsed:?} below {T38_DEADLINE_FLOOR:?}; \
         the full-backlog deadline path was not exercised (fail-fast?)"
    );
    assert!(
        phase_a_elapsed < T38_BOUNDED_CEILING,
        "t38 phase A took {phase_a_elapsed:?} at/above {T38_BOUNDED_CEILING:?}; \
         the UDS connect was not bounded by the deadline"
    );
    assert!(
        serve.is_running(),
        "t38: serve exited after the phase-A 503"
    );
    let err_a = serve.err_text();
    assert!(
        !err_a.contains("panicked"),
        "t38: serve stderr panic during phase A:\n{err_a}"
    );

    // Release the recovery acceptor: drain the stale prefill queue, then
    // drop the main-thread prefill client ends.
    release_drain.store(true, Ordering::Release);
    assert!(
        wait_until(T38_DRAIN_WAIT, || drained.load(Ordering::Acquire)),
        "t38: recovery acceptor did not drain the stale backlog within {T38_DRAIN_WAIT:?}"
    );
    drop(prefill);
    let stale_drained = drain_count.load(Ordering::Relaxed);
    eprintln!(
        "qa460-t38 recovery drain complete: stale_accepted={stale_drained} (phase-B accepts counted after the session)"
    );
    assert!(
        stale_drained >= 1,
        "t38: recovery drain accepted no stale prefill connection"
    );

    // Phase B: the pre-flight connect now succeeds; mint a ticket and run a
    // full Ordered WS session (ready 120x40 -> ORD-1/2/3 -> Close -> EOF).
    let ticket_b = serve.mint_ticket("qa460t38recovery");
    let mut ws = open_ws(port, "qa460t38recovery", Some(&ticket_b), &origin)
        .expect("t38 recovery WS upgrade");
    let ready = expect_event(&mut ws, T38_RECOVERY_TIMEOUT, "t38 recovery ready");
    let ready_text = match ready {
        WsEvent::Message(OP_TEXT, payload) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("t38: expected ready Text, got {other:?}"),
    };
    assert!(
        ready_text.contains("\"type\":\"ready\"")
            && ready_text.contains("\"mode\":\"observe\"")
            && ready_text.contains("\"address\":\"qa460t38recovery\"")
            && ready_text.contains("\"cols\":120")
            && ready_text.contains("\"rows\":40"),
        "t38 recovery ready payload mismatch: {ready_text}"
    );
    assert_eq!(
        expect_binary(&mut ws, T38_RECOVERY_TIMEOUT, "t38 recovery ORD-1"),
        b"ORD-1"
    );
    assert_eq!(
        expect_binary(&mut ws, T38_RECOVERY_TIMEOUT, "t38 recovery ORD-2"),
        b"ORD-2"
    );
    assert_eq!(
        expect_binary(&mut ws, T38_RECOVERY_TIMEOUT, "t38 recovery ORD-3"),
        b"ORD-3"
    );
    ws.send_close(1000).expect("t38 recovery Close echo write");
    let (close_code, _close_reason) = expect_close(&mut ws, T38_RECOVERY_TIMEOUT);
    assert_eq!(close_code, 1000, "t38 recovery echoed Close code");
    let trailing = ws
        .read_eof(Duration::from_secs(10))
        .expect("t38 recovery clean EOF after Close echo");
    assert!(
        trailing.is_empty(),
        "t38 recovery: {} trailing byte(s) after clean EOF",
        trailing.len()
    );

    // Let the recovery fake handler threads settle, then stop and join the
    // accept loop (the listener is nonblocking so the stop is observed within
    // one 10 ms poll).
    thread::sleep(Duration::from_millis(300));
    accept_stop.store(true, Ordering::Release);
    let _ = acceptor.join();

    // Final recovery connection accounting. Both the ticket POST and the WS
    // upgrade run the full `open_attach` pre-flight (attach.rs:1081 and
    // attach.rs:1387), so phase B drives exactly FOUR accepted UDS
    // connections against the recovered listener:
    //   1. ticket POST: one-shot `terminal.get` RPC;
    //   2. ticket POST: eager `HerdrAttachStream::open` hello handshake, whose
    //      stream is dropped as soon as the ticket is minted (the fake's
    //      Ordered writes can race that drop and log a benign Broken pipe);
    //   3. WS upgrade: a second `terminal.get` RPC (independent authorize /
    //      observability re-check inside `handle_stream`);
    //   4. WS upgrade: the real attach stream that carries the Ordered frames
    //      bridged to the WebSocket client above.
    let recovery_accepted = accepted_total.load(Ordering::Relaxed);
    let recovery_rpc = rpc_calls.load(Ordering::Relaxed);
    let recovery_hellos = hellos.load(Ordering::Relaxed);
    let recovery_framed = framed.load(Ordering::Relaxed);
    eprintln!(
        "qa460-t38 recovery phase-B counts: accepted={recovery_accepted} terminal_get_rpc={recovery_rpc} hello_conns={recovery_hellos} framed_attach={recovery_framed}"
    );
    assert_eq!(
        recovery_accepted, 4,
        "t38: phase B must accept exactly 4 UDS connections (ticket RPC + ticket eager attach + WS RPC + WS attach), got {recovery_accepted}"
    );
    assert_eq!(
        recovery_rpc, 2,
        "t38: exactly two terminal.get one-shot RPCs (ticket pre-flight + WS pre-flight), got {recovery_rpc}"
    );
    assert_eq!(
        recovery_hellos, 2,
        "t38: exactly two hello attach handshakes (eager ticket pre-flight + WS), got {recovery_hellos}"
    );
    assert_eq!(
        recovery_framed, 2,
        "t38: exactly two attach wire frames read, got {recovery_framed}"
    );

    // Graceful shutdown of the real serve (no parked workers remain).
    serve.send_sigterm();
    let exit = serve.wait_exit(T38_SHUTDOWN_TIMEOUT);
    eprintln!("qa460-t38 shutdown: exit={exit:?} ceiling={T38_SHUTDOWN_TIMEOUT:?}");
    assert_eq!(
        exit,
        Some(0),
        "t38: SIGTERM must yield exit 0, got {exit:?}"
    );
    let err_final = serve.err_text();
    assert!(
        !err_final.contains("panicked"),
        "t38: serve stderr panic during shutdown:\n{err_final}"
    );
    serve.archive_logs();

    let phase_a_ms = phase_a_elapsed.as_millis();
    let floor_ms = T38_DEADLINE_FLOOR.as_millis();
    let ceiling_ms = T38_BOUNDED_CEILING.as_millis();
    let recovery_ticket_len = ticket_b.len();
    let shutdown_exit = format!("{exit:?}");
    let telemetry = format!(
        "test=qa460_t38_r11_uds_backlog_bounded_timeout_recovery\n\
         phase_a_status=503\nphase_a_elapsed_ms={phase_a_ms}\n\
         deadline_floor_ms={floor_ms}\nbounded_ceiling_ms={ceiling_ms}\n\
         prefill_slots={prefill_slots}\neagain_probes={eagain_probes}\nstale_drained={stale_drained}\n\
         recovery_accepted={recovery_accepted}\n\
         recovery_terminal_get_rpc={recovery_rpc}\n\
         recovery_hello_conns={recovery_hellos}\n\
         recovery_framed_attach={recovery_framed}\n\
         recovery_ticket_len={recovery_ticket_len}\n\
         shutdown_exit={shutdown_exit}\n"
    );
    fs::write(evidence_dir(tag).join("t38-telemetry.txt"), telemetry).expect("write t38 telemetry");
    eprintln!(
        "qa460-t38 PASS: full-backlog connect bounded 503 at {phase_a_ms}ms + Ordered recovery session"
    );
}

// === t39 (R11 M3): >64-connection shed overflow safety + admission isolation

/// R11 M3 t39: saturate the busy/shed path at 80 holder connections (past
/// `MAX_SHED_QUEUE = 64`) with open/unresponsive peers and prove the receive
/// loop, refusal path and subsequent valid admission are not stalled. The
/// topology is the hardened t32/t37 barrier scaled to T39_HOLDER_COUNT:
/// 16 armed T32Park workers pin the pool, 64 A1 POSTs queue, the 1024-GET
/// fill blob saturates the 1040 outstanding cap and is shed at its 961st
/// request, then 80 pipelined lazy A2s traverse the R12 EOF-gated shed path.
#[test]
fn qa460_t39_r11_shed_overflow_80_conns_admission_isolation() {
    let mut h = Harness::start("t39-overflow-80", ScriptKind::T32Park, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let host = h.host();
    let viewer = h.viewer.clone();
    let serve_pid = h.child.id();

    // /proc thread-name sampler covering the storm + settle window (same
    // cap/persistence tooth as t37).
    let sample_stop = Arc::new(AtomicBool::new(false));
    let sample_stop_w = Arc::clone(&sample_stop);
    let sampler = thread::spawn(move || -> (usize, Vec<String>, Vec<String>, u64, u64) {
        let mut peak = 0_usize;
        let mut peak_comms: Vec<String> = Vec::new();
        let mut last_comms: Vec<String> = Vec::new();
        let mut sample_count = 0_u64;
        let mut shed_samples = 0_u64;
        while !sample_stop_w.load(Ordering::Relaxed) {
            let comms = proc_thread_comms(serve_pid);
            sample_count += 1;
            let shed = comms
                .iter()
                .filter(|comm| comm.starts_with("serve-shed-"))
                .count();
            if shed > 0 {
                shed_samples += 1;
            }
            if shed > peak {
                peak = shed;
                peak_comms = comms.clone();
            }
            last_comms = comms;
            thread::sleep(T39_SAMPLE_INTERVAL);
        }
        (peak, peak_comms, last_comms, sample_count, shed_samples)
    });

    h.fake.arm_t32_park();
    let mut parks: Vec<TcpStream> = Vec::with_capacity(T39_HOLDER_COUNT);

    // R15 wave barrier closing the R14 t39 Round-1 434 B hole (QA-R14-
    // VERDICT-FINDINGS.md §2): all 80 A1 POSTs were previously written
    // before any rendezvous, and under contention one lagging holder A1 was
    // still un-offered when the 1024-GET fill saturated the 16-active +
    // 1024-queued pool. The A1s are now issued in two waves. Wave 1 is
    // exactly the T32_PARK_COUNT (16) connections the 16 serve-request
    // workers can pin; the park rendezvous proves all 16 wave-1 A1s
    // traversed relay -> tiny_http parser -> single receive loop -> worker
    // -> UDS fake before wave 2 (the 64 queue occupants) is written.
    for i in 0..T32_PARK_COUNT {
        parks.push(storm_holder_a1(
            port, &host, &origin, &viewer, "qa460t39", i,
        ));
    }

    // Hardened park barrier: exactly 16 wave-1 holders reach the armed fake.
    // The 45 s deadline + 5 s progress mirrors the R10 cold-matrix
    // hardening; the exact `>= 16` requirement is unchanged.
    let park_deadline = Instant::now() + T39_PARK_BARRIER_TIMEOUT;
    let mut park_progress_at = Instant::now();
    let parked_total = loop {
        let count = h.fake.parked_count();
        if count >= T32_PARK_COUNT as u64 {
            break count;
        }
        if Instant::now() >= park_deadline {
            break count;
        }
        if park_progress_at.elapsed() >= STORM_BARRIER_PROGRESS {
            eprintln!(
                "qa460-t39 park barrier progress: parked={count}/{T32_PARK_COUNT} \
                 wave1={T32_PARK_COUNT} wave2-pending={} [{}]",
                T39_HOLDER_COUNT - T32_PARK_COUNT,
                storm_barrier_diag(serve_pid, &h.fake)
            );
            park_progress_at = Instant::now();
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        parked_total >= T32_PARK_COUNT as u64,
        "t39: wave-1 park rendezvous failed: only {parked_total}/{T32_PARK_COUNT} \
         herdr parks from {T32_PARK_COUNT} wave-1 holders within {T39_PARK_BARRIER_TIMEOUT:?}; \
         {}; serve.err tail:\n{}\nserve.out tail:\n{}",
        storm_barrier_diag(serve_pid, &h.fake),
        tail_chars(&h.err_text(), 6000),
        tail_chars(&h.out_text(), 2000)
    );
    let wave1_roster = h.fake.parked_terminals_snapshot();
    eprintln!("qa460-t39 wave-1 park rendezvous OK: {wave1_roster:?}");
    // Wave indexing invariant: parks[i] must be holder terminal qa460t39{i}
    // for the A2 flood loop (`parks.iter_mut().enumerate()` formats the
    // terminal from the index). Wave 1 is indices 0..15, so the parked
    // roster must name exactly qa460t390..15 (order is scheduler-dependent).
    let mut wave1_terminals: Vec<String> = wave1_roster
        .iter()
        .filter_map(|entry| entry.split_once(':').map(|(_, term)| term.to_owned()))
        .collect();
    wave1_terminals.sort();
    let mut expected_wave1: Vec<String> = (0..T32_PARK_COUNT)
        .map(|i| format!("qa460t39{i}"))
        .collect();
    // Sort the expectation with the same lexicographic key (numeric order
    // would put qa460t3910..15 before qa460t392).
    expected_wave1.sort();
    assert_eq!(
        wave1_terminals, expected_wave1,
        "t39: wave-1 parked roster mismatch (wave/index invariant broken)"
    );

    // Wave 2: the remaining 64 CL:0 A1s occupy the Workers queue behind the
    // 16 pinned active workers. Issued only after the wave-1 rendezvous.
    for i in T32_PARK_COUNT..T39_HOLDER_COUNT {
        parks.push(storm_holder_a1(
            port, &host, &origin, &viewer, "qa460t39", i,
        ));
    }

    // Explicit all-A1-admitted fence before the fill storm. No black-box
    // queue-depth/admission counter exists (tiny_http per-connection parser
    // threads push into a shared MessagesQueue; the std-only suite cannot
    // read serve internals and the squash scope forbids Cargo.toml/libc),
    // so rendezvous on the serve-side kernel receive queues draining:
    // once every one of the 80 serve sockets shows rx_queue == 0, every A1
    // head has been read by a parser thread. The calibrated 250 ms
    // parse->receive-loop->offer settle from R14 is retained below.
    let fence_started = Instant::now();
    let rx_drained = wait_serve_rx_drained(port, T39_HOLDER_COUNT, Duration::from_secs(10));
    eprintln!(
        "qa460-t39 wave-2 admission fence: rx_drained={rx_drained} after {:?}; {}",
        fence_started.elapsed(),
        storm_barrier_diag(serve_pid, &h.fake)
    );
    assert!(
        rx_drained,
        "t39: wave-2 kernel-drain fence timed out: established_serve_sockets={} \
         (expected {T39_HOLDER_COUNT}); {}; serve.err tail:\n{}",
        serve_established_count(port),
        storm_barrier_diag(serve_pid, &h.fake),
        tail_chars(&h.err_text(), 6000)
    );
    thread::sleep(Duration::from_millis(250));

    // Saturation barrier. The Workers outstanding cap is 16 active + 1024
    // queued = 1040; the queue already holds 64 holder A1s, so the fill
    // blob's first 960 GETs fill it and the 961st request is offer-rejected
    // with a per-conn in-flight count > 1 -> shed -> the fill conn closes.
    let mut fill = tcp_connect(port).expect("t39 fill connect");
    let mut blob = String::new();
    for i in 0..T32_FILL_QUEUE {
        let _ = write!(
            blob,
            "GET /qa460-t39-fill-{i} HTTP/1.1\r\nHost: {host}\r\n\r\n"
        );
    }
    let _ = write!(
        blob,
        "GET /qa460-t39-fill-probe HTTP/1.1\r\nHost: {host}\r\n\r\n"
    );
    fill.write_all(blob.as_bytes())
        .expect("t39 fill blob write");
    let (fill_closed, fill_bytes) = drain_until_closed(&mut fill, Duration::from_secs(8));
    assert!(
        fill_closed,
        "t39: queue-cap fill probe did not close the fill conn; {} trailing bytes",
        fill_bytes.len()
    );
    drop(fill);

    // Six fresh observers are in flight BEFORE the lazy burst so they sample
    // the whole >64 window; BUSY_REFUSERS=4 answers them on dedicated
    // `serve-busy` threads (the extra two wait on the bounded busy queue).
    let observer_paths: [&'static str; T39_OBSERVER_COUNT] = [
        "/qa460-t39-observer-0",
        "/qa460-t39-observer-1",
        "/qa460-t39-observer-2",
        "/qa460-t39-observer-3",
        "/qa460-t39-observer-4",
        "/qa460-t39-observer-5",
    ];
    let observers: Vec<_> = observer_paths
        .iter()
        .map(|path| spawn_t34_observer(port, path))
        .collect();

    // Fire the headers-only CL:64KiB lazy A2 at every one of the 80 holder
    // conns (each already carries its CL:0 A1 on the same front connection,
    // so ConnectionInFlight.count == 2 and every A2 takes shed("busy-in-flight")).
    let flood_started = Instant::now();
    for (i, park) in parks.iter_mut().enumerate() {
        let lazy_a2 = format!(
            "POST /api/agents/qa460t39{i}/attach-ticket HTTP/1.1\r\n\
             Host: {host}\r\n\
             Origin: {origin}\r\n\
             Authorization: Bearer {viewer}\r\n\
             Content-Length: {T39_LAZY_LENGTH}\r\n\
             \r\n"
        );
        park.write_all(lazy_a2.as_bytes())
            .unwrap_or_else(|error| panic!("t39 lazy A2 on holder {i} write failed: {error}"));
    }

    // Drain all 80 holder conns concurrently.
    let mut drain_handles = Vec::with_capacity(T39_HOLDER_COUNT);
    for (i, mut park) in parks.into_iter().enumerate() {
        drain_handles.push(thread::spawn(move || {
            let started = Instant::now();
            let (closed, bytes) = drain_until_closed(&mut park, T39_LAZY_SHED_TIMEOUT);
            (i, closed, bytes.len(), started.elapsed(), bytes)
        }));
    }
    let mut drain_reports = Vec::with_capacity(T39_HOLDER_COUNT);
    for handle in drain_handles {
        drain_reports.push(handle.join().expect("t39 drain thread join"));
    }
    let flood_elapsed = flood_started.elapsed();

    thread::sleep(T39_POST_FLOOD_SETTLE);
    sample_stop.store(true, Ordering::Release);
    let (peak_shed_threads, peak_comms, last_comms, sample_count, shed_samples) =
        sampler.join().expect("t39 /proc sampler join");

    let steady_comms = proc_thread_comms(serve_pid);
    let steady_shed = steady_comms
        .iter()
        .filter(|comm| comm.starts_with("serve-shed-"))
        .count();
    let steady_busy = steady_comms
        .iter()
        .filter(|comm| comm.starts_with("serve-busy"))
        .count();
    eprintln!(
        "qa460-t39 steady /proc snapshot: serve-shed={steady_shed} serve-busy={steady_busy} \
         comms={steady_comms:?}"
    );

    // Same-process post-storm liveness probe: the saturated serve must still
    // answer a fresh observer promptly (busy 503) rather than stall.
    let post_observer = spawn_t34_observer(port, "/qa460-t39-post-storm-observer");

    let mut max_close_latency = Duration::ZERO;
    let mut closed_count = 0_usize;
    let mut with_503 = 0_usize;
    for (i, closed, byte_len, latency, bytes) in &drain_reports {
        max_close_latency = max_close_latency.max(*latency);
        if *closed {
            closed_count += 1;
        }
        let has_503 = bytes
            .windows(b"HTTP/1.1 503".len())
            .any(|window| window == b"HTTP/1.1 503");
        if has_503 {
            with_503 += 1;
        }
        if *i < 8 || *i % 10 == 0 {
            eprintln!(
                "qa460-t39 holder {i}: closed={closed} bytes={byte_len} close_latency={}ms",
                latency.as_millis()
            );
        }
        assert!(
            *closed,
            "t39: holder {i} was not severed within {T39_LAZY_SHED_TIMEOUT:?}; \
             bytes={byte_len}B preview={:?}; barrier diag: {}",
            lossy_preview(bytes, 4096),
            storm_barrier_diag(serve_pid, &h.fake)
        );
        assert!(
            *latency < T39_LAZY_SHED_TIMEOUT,
            "t39: holder {i} teardown latency {latency:?} exceeded the shed ceiling"
        );
        assert!(
            !has_503,
            "t39: holder {i} carried HTTP 503 bytes during the lazy shed; bytes={}B \
             preview={:?}; barrier diag: {}",
            bytes.len(),
            lossy_preview(bytes, 8192),
            storm_barrier_diag(serve_pid, &h.fake)
        );
    }
    eprintln!(
        "qa460-t39 flood: closed={closed_count}/{T39_HOLDER_COUNT} in {flood_elapsed:?} \
         max_per_conn={max_close_latency:?} with_503_bytes={with_503}; sampler samples={sample_count} \
         shed-visible samples={shed_samples}; peak serve-shed={peak_shed_threads}; last comms={last_comms:?}"
    );
    assert_eq!(
        closed_count, T39_HOLDER_COUNT,
        "t39: not all {T39_HOLDER_COUNT} overflow conns were closed"
    );
    assert_eq!(
        with_503, 0,
        "t39: {with_503} overflow holder conns carried 503 bytes (lazy shed must sever, not answer)"
    );

    assert!(
        (1..=T39_MAX_SHED_THREADS).contains(&steady_shed),
        "t39: post-flood steady serve-shed count {steady_shed} outside 1..={T39_MAX_SHED_THREADS}; \
         comms={steady_comms:?} peak={peak_shed_threads} last={last_comms:?}"
    );
    assert!(
        steady_shed <= T39_MAX_SHED_THREADS,
        "t39: steady serve-shed count {steady_shed} exceeded SHED_REAPERS={T39_MAX_SHED_THREADS}"
    );
    assert!(
        (1..=T39_MAX_SHED_THREADS).contains(&peak_shed_threads),
        "t39: sampler peak serve-shed count {peak_shed_threads} outside 1..={T39_MAX_SHED_THREADS}; \
         peak comms={peak_comms:?} last={last_comms:?}"
    );
    assert!(
        shed_samples >= 5,
        "t39: serve-shed threads visible in only {shed_samples}/{sample_count} samples; last={last_comms:?}"
    );

    for (idx, handle) in observers.into_iter().enumerate() {
        let (status, body, latency) = handle.join().expect("t39 observer join");
        let text = String::from_utf8_lossy(&body);
        eprintln!(
            "qa460-t39 observer {idx}: status={status} latency={}ms body={text}",
            latency.as_millis()
        );
        assert_eq!(status, 503, "t39: observer {idx} must receive the busy 503");
        assert!(
            text.contains("\"error\":\"busy: too many requests at once\""),
            "t39: observer {idx} busy body mismatch: {text}"
        );
        assert!(
            latency < T39_OBSERVER_LATENCY_CEILING,
            "t39: observer {idx} 503 latency {latency:?} exceeded {T39_OBSERVER_LATENCY_CEILING:?}; \
             the receive loop may be stalled in the >64 shed cleanup"
        );
    }

    let (post_status, post_body, post_latency) =
        post_observer.join().expect("t39 post-storm observer join");
    let post_text = String::from_utf8_lossy(&post_body);
    eprintln!(
        "qa460-t39 post-storm observer: status={post_status} latency={}ms body={post_text}",
        post_latency.as_millis()
    );
    assert_eq!(
        post_status, 503,
        "t39: post-storm observer must still get the busy 503, got {post_status}"
    );
    assert!(
        post_latency < T39_POST_OBSERVER_CEILING,
        "t39: post-storm observer latency {post_latency:?} exceeded {T39_POST_OBSERVER_CEILING:?}"
    );

    assert!(
        h.is_running(),
        "t39: storm serve exited during the overflow flood"
    );
    let err_storm = h.err_text();
    let did_not_sever = err_storm.matches("did not sever within 50 ms").count();
    let overflow64_unconfirmed = err_storm
        .matches("shed queue exceeded 64 with unconfirmed bridge EOF")
        .count();
    let reaper_spawn_fail = err_storm.contains("no thread for lazy-body shed reaper");
    let busy_spawn_fail = err_storm.contains("no thread to answer busy refusals");
    let panicked = err_storm.contains("panicked");
    eprintln!(
        "qa460-t39 storm markers: did_not_sever_50ms={did_not_sever} \
         overflow64_unconfirmed={overflow64_unconfirmed} reaper_spawn_fail={reaper_spawn_fail} \
         busy_spawn_fail={busy_spawn_fail} panicked={panicked}"
    );
    assert!(!panicked, "t39: storm serve stderr panic:\n{err_storm}");
    assert!(
        !reaper_spawn_fail,
        "t39: a serve-shed reaper thread failed to spawn:\n{err_storm}"
    );
    assert!(
        !busy_spawn_fail,
        "t39: a serve-busy refusal thread failed to spawn:\n{err_storm}"
    );
    assert_eq!(
        overflow64_unconfirmed, 0,
        "t39: the R12 unconfirmed-EOF >64 overflow marker must not occur for real \
         BoundServer bridges (every gate carries Some(Weak<TcpStream>)):\n{err_storm}"
    );
    // `did_not_sever_50ms` is the recoverable R12 fallback warning (the
    // direct ensure_bridge_eof path still closes the conn); it is recorded
    // as telemetry but is not a hard failure — the behavioral teeth above
    // (all 80 closed promptly, observers prompt, phase B healthy) are the
    // acceptance contract.

    // Tear down the saturated storm harness (Drop SIGKILLs the serve and
    // archives logs/frames) before the post-storm admission wave. The storm
    // process's own serve-request pool is intentionally exhausted by the 16
    // permanent T32Park workers + full queue; the observer 503s above prove
    // its receive/refusal path stayed live.
    drop(h);

    // Phase B: a fresh serve must admit a full real ticket->WS wave after
    // the 80-conn >64 storm cycle — the mandated "subsequent valid requests"
    // admission tooth, using the proven R10Handoff contract.
    let mut h2 = Harness::start(
        "t39-post-storm-admission",
        ScriptKind::R10Handoff,
        Vec::new(),
    );
    let port2 = h2.port;
    let origin2 = h2.origin();
    let wave_started = Instant::now();
    let mut durations: Vec<Duration> = Vec::with_capacity(T39_POST_SESSION_COUNT);
    let mut failures: Vec<String> = Vec::new();
    let mut tickets = Vec::with_capacity(T39_POST_SESSION_COUNT);
    for i in 0..T39_POST_SESSION_COUNT {
        tickets.push(h2.mint_ticket(&format!("qa460t39post{i}")));
    }
    let mut wave_handles = Vec::with_capacity(T39_POST_SESSION_COUNT);
    for (i, ticket) in tickets.into_iter().enumerate() {
        let origin = origin2.clone();
        wave_handles.push(thread::spawn(move || {
            t36_handoff_session(port2, &origin, &format!("qa460t39post{i}"), &ticket)
        }));
    }
    for handle in wave_handles {
        match handle.join().expect("t39 phase-B session thread join") {
            Ok(elapsed) => durations.push(elapsed),
            Err(report) => failures.push(report),
        }
    }
    let wave_elapsed = wave_started.elapsed();
    eprintln!(
        "qa460-t39 phase B: {}/{} handoff sessions ok in {wave_elapsed:?}; per-session={durations:?}",
        durations.len(),
        T39_POST_SESSION_COUNT
    );
    assert!(
        failures.is_empty(),
        "t39 phase-B post-storm handoff wave had {} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(durations.len(), T39_POST_SESSION_COUNT);
    assert!(
        wave_elapsed < T39_POST_WAVE_TIMEOUT,
        "t39 phase-B wave took {wave_elapsed:?}, exceeding {T39_POST_WAVE_TIMEOUT:?}"
    );
    assert!(
        h2.is_running(),
        "t39 phase-B serve exited during the handoff wave"
    );
    let err_b = h2.err_text();
    assert!(
        !err_b.contains("panicked"),
        "t39 phase-B serve stderr panic:\n{err_b}"
    );
    assert!(
        !err_b.contains("no thread for an attach session"),
        "t39 phase-B attach session thread spawn failure:\n{err_b}"
    );
    let health_ticket = h2.mint_ticket("qa460t39-health");
    assert_eq!(
        health_ticket.len(),
        43,
        "t39 health ticket after the post-storm wave"
    );
    eprintln!(
        "qa460-t39 PASS: 80-conn >64 shed storm all-closed/503-free + observer isolation + \
         {T39_POST_SESSION_COUNT} post-storm handoff sessions + health ticket"
    );
}

// === t40 (R12): F4 decoder capacity — ~127 KiB legal prefix + 16 KiB burst
// ending Close(1000) must echo 1000, not 1009 ============================

/// R12 t40 (Codex High CR R11 P2/F4): the attach session's client read loop
/// must limit each read to the decoder's remaining capacity and decode frames
/// between reads. On the R12 base (@aafe7b9bf, identical src to the R11 QA
/// parent) the read loop only breaks when `decoder.buffer_len() >=
/// MAX_CLIENT_BUF` (128 KiB) but always reads a full 16 KiB
/// `CLIENT_READ_CHUNK`; `WsDecoder::push` rejects a push that would cross the
/// cap with `CLOSE_TOO_BIG` (1009) and appends nothing. A legal ~127 KiB
/// pre-upgrade pipeline prefix that leaves 536 B decoder headroom, followed
/// after the 101 by a live 16 KiB valid frame burst ending in `Close(1000)`,
/// therefore makes the session queue a 1009 protocol close (the truncating
/// close path drops the not-yet-flushed prefix Pongs) before the burst's
/// valid Close is decoded. The R13 capacity-aware read/decode fix must drain
/// every prefix Ping and answer the burst Close with 1000.
///
/// Determinism calibration (archived under
/// /data01/t3-evidence/qa460-r12-seed-qa/calib/): the first draft used
/// `ScriptKind::Ordered`, whose fake herdr emits RESIZE + ORD-1/2/3 BEFORE
/// the 101; those frames make run_session's first `poll` return with only the
/// herdr fd ready (`client_rev=0`), so the client read phase is skipped on
/// iteration 1 and the primed 130,536-byte prefix is fully decoded/Pong'd in
/// the event phase before the burst is read with an empty decoder. That draft
/// was green 5/5 on the buggy base (a false tooth). This version uses
/// `ScriptKind::Idle`: the fake completes the attach handshake but sends no
/// frames, so the first poll (200 ms tick) blocks until the post-101 burst is
/// readable on the leased client socket; iteration 1's read phase then runs
/// with `decoder.buffer_len() == 130536` and the first 16 KiB read crosses
/// the cap -> deterministic Close(1009) with zero Pongs on the base.
#[test]
fn qa460_t40_r12_pipeline_prefix_capacity_burst_close_1000_not_1009() {
    // Mirrors attach.rs `MAX_CLIENT_BUF` / `MAX_PIPELINED_UPGRADE` (128 KiB).
    const T40_MAX_CLIENT_BUF: usize = 128 * 1024;
    const T40_PREFIX_PING_PAYLOAD: usize = 120; // control-frame payload (<= 125)
    const T40_PREFIX_PING_COUNT: usize = 1036;
    // Each masked Ping wire frame: 2 header + 4 mask + 120 payload = 126 B.
    const T40_PREFIX_FRAME_WIRE: usize = 2 + 4 + T40_PREFIX_PING_PAYLOAD;
    const T40_BURST_PING_COUNT: usize = 130;

    // Idle (not Ordered): no pre-101 herdr frames, so the first session poll
    // cannot early-return on the herdr fd and skip the primed-buffer read.
    let mut h = Harness::start("t40-prefix-cap", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460t40");

    let mut prefix = Vec::with_capacity(T40_PREFIX_PING_COUNT * T40_PREFIX_FRAME_WIRE);
    let ping_payload = [0xAB_u8; T40_PREFIX_PING_PAYLOAD];
    for i in 0..T40_PREFIX_PING_COUNT {
        let mask = [
            u8::try_from(i & 0xff).expect("mask low byte fits u8"),
            u8::try_from((i >> 8) & 0xff).expect("mask high byte fits u8"),
            0x5A,
            0xA5,
        ];
        prefix.extend_from_slice(&mask_frame(OP_PING, true, &ping_payload, mask));
    }
    let prefix_len = prefix.len();
    let expected_prefix_len = T40_PREFIX_PING_COUNT * T40_PREFIX_FRAME_WIRE;
    assert_eq!(
        prefix_len, expected_prefix_len,
        "t40 prefix frame math: {prefix_len} != {expected_prefix_len}"
    );
    assert!(
        prefix_len > T40_MAX_CLIENT_BUF - 1024 && prefix_len <= T40_MAX_CLIENT_BUF,
        "t40 prefix {prefix_len} bytes must be in ({}, {}] — legal but leave <1 KiB headroom",
        T40_MAX_CLIENT_BUF - 1024,
        T40_MAX_CLIENT_BUF
    );
    let prefix_headroom = T40_MAX_CLIENT_BUF - prefix_len;
    eprintln!(
        "qa460-t40 prefix: frames={T40_PREFIX_PING_COUNT} bytes={prefix_len} \
         decoder_headroom={prefix_headroom}"
    );

    // Upgrade head plus the legal prefix in one write: a client that pipelines
    // its first WS frames directly behind the upgrade request. The relay lease
    // path concatenates the bridge-drained prefix with the frozen tail and
    // hands the combined buffer to run_session as the initial decoder bytes.
    let mut blob = upgrade_request_bytes(
        port,
        "qa460t40",
        Some(&ticket),
        RFC_KEY,
        &origin,
        None,
        "1.1",
        &[],
    );
    blob.extend_from_slice(&prefix);
    let mut ws = open_ws_bytes(port, &blob).expect("t40 upgrade with pipeline prefix");
    assert_eq!(
        ws.accept(),
        Some(RFC_ACCEPT),
        "t40 101 Sec-WebSocket-Accept mismatch"
    );

    // After the 101 is read, send a live ~16 KiB valid burst: 130 masked
    // 120-byte Pings (130 * 126 = 16,380 B) plus one masked Close(1000)
    // frame (2 header + 4 mask + 2 payload = 8 B) = 16,388 B. The first
    // 16 KiB read chunk returns 16,384 B while the decoder still holds the
    // undrained 130,536 B prefix: 130,536 + 16,384 = 146,920 > 131,072, so
    // on the buggy base `push` fails with 1009 before any burst frame is
    // decoded (the gate only tested `buffer_len() >= MAX_CLIENT_BUF`, and
    // 130,536 < 131,072 let the full chunk through).
    let mut burst = Vec::with_capacity(T40_BURST_PING_COUNT * T40_PREFIX_FRAME_WIRE + 8);
    for i in 0..T40_BURST_PING_COUNT {
        let mask = [
            u8::try_from((i & 0xff).wrapping_add(1)).expect("burst mask byte fits u8"),
            0x33,
            0x66,
            0x99,
        ];
        burst.extend_from_slice(&mask_frame(OP_PING, true, &ping_payload, mask));
    }
    burst.extend_from_slice(&mask_frame(
        OP_CLOSE,
        true,
        &1000_u16.to_be_bytes(),
        WS_MASK,
    ));
    let burst_len = burst.len();
    ws.send_raw_bytes(&burst)
        .expect("t40 live burst + Close write");
    eprintln!("qa460-t40 burst: pings={T40_BURST_PING_COUNT} bytes={burst_len} ending Close(1000)");

    // Drain until the terminal Close. The Idle fake herdr stays silent after
    // the handshake, so `messages` stays 0; every Ping the server decodes is
    // answered with a Pong and counted. On the buggy base the terminal frame
    // is the 1009 protocol close with zero Pongs (the truncating close drops
    // the prefix Pong queue); on the R13-fixed tree it is the echoed 1000
    // after all 1,166 Pings.
    let drain_deadline = Instant::now() + Duration::from_mins(1);
    let mut pongs = 0_u32;
    let mut messages = 0_u32;
    let mut close_seen: Option<(u16, String)> = None;
    loop {
        assert!(
            Instant::now() < drain_deadline,
            "t40: no Close within 60s; pongs={pongs} messages={messages} close={close_seen:?}"
        );
        ws.set_read_timeout(Duration::from_secs(10));
        match ws.next_event() {
            Ok(Some(WsEvent::Close(code, reason))) => {
                close_seen = Some((code, String::from_utf8_lossy(&reason).into_owned()));
                break;
            }
            Ok(Some(WsEvent::Pong(_))) => pongs += 1,
            Ok(Some(WsEvent::Message(..))) => messages += 1,
            Ok(Some(WsEvent::Ping(_))) => {
                panic!("t40: observe server must not send unsolicited Ping frames")
            }
            Ok(None) => panic!("t40: WS EOF before Close; pongs={pongs} messages={messages}"),
            Err(error) => panic!("t40: reading event stream: {error}"),
        }
    }

    let (code, close_reason) = close_seen.expect("t40 close frame recorded");
    eprintln!(
        "qa460-t40 close: code={code} reason={close_reason:?} pongs={pongs} messages={messages}"
    );
    assert_eq!(
        code, 1000,
        "t40 F4 regression: expected Close(1000) echo of the burst Close, got \
         Close({code}) (1009 = decoder read-overflow protocol failure); \
         prefix={prefix_len} headroom={prefix_headroom} burst={burst_len} \
         pongs={pongs} messages={messages}"
    );
    // Strict frame order means every legal prefix/burst Ping is decoded and
    // Pong'd before the terminal Close echo.
    assert_eq!(
        pongs as usize,
        T40_PREFIX_PING_COUNT + T40_BURST_PING_COUNT,
        "t40: all {T40_PREFIX_PING_COUNT} prefix + {T40_BURST_PING_COUNT} burst Pings \
         must be Pong'd before Close; got {pongs} pongs"
    );

    // The Close handshake completes with a clean FIN and no trailing bytes.
    let trailing = ws
        .read_eof(Duration::from_secs(10))
        .expect("t40 clean EOF after Close(1000)");
    assert!(
        trailing.is_empty(),
        "t40: expected Close-then-FIN with no trailing bytes, got {} byte(s): {:?}",
        trailing.len(),
        String::from_utf8_lossy(&trailing[..trailing.len().min(64)])
    );
    assert!(
        h.is_running(),
        "t40: serve exited during the capacity burst"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t40: serve stderr panic:\n{err_text}"
    );
    eprintln!(
        "qa460-t40 PASS: prefix={prefix_len}B (headroom={prefix_headroom}B) + burst={burst_len}B \
         -> Close(1000), pongs={pongs}, messages={messages}, clean EOF"
    );
}
#[test]
fn qa460_t41_r15_fatal_parse_close_flush_fast_no_grace_hang() {
    let mut h = Harness::start("t41-fatal-flush", ScriptKind::Idle, Vec::new());
    let port = h.port;
    let origin = h.origin();
    let ticket = h.mint_ticket("qa460t41");
    let mut ws = open_ws(port, "qa460t41", Some(&ticket), &origin).expect("t41 upgrade");
    assert_eq!(
        ws.accept(),
        Some(RFC_ACCEPT),
        "t41 101 Sec-WebSocket-Accept mismatch"
    );

    // Fatal unmasked text frame (`81 05 hello`; MASK bit clear -> decoder
    // protocol error 1002) immediately followed by a legal masked Ping tail:
    // undrained client input of the kind the R14 busy-spin surface keeps
    // polling through the 2 s grace. The client never echoes Close and never
    // shuts its write side.
    let fatal_unmasked = [0x81_u8, 0x05, b'h', b'e', b'l', b'l', b'o'];
    let tail_ping = mask_frame(OP_PING, true, &[0x41_u8; 16], WS_MASK);
    let mut blob = Vec::with_capacity(fatal_unmasked.len() + tail_ping.len());
    blob.extend_from_slice(&fatal_unmasked);
    blob.extend_from_slice(&tail_ping);

    let t_send = Instant::now();
    ws.send_raw_bytes(&blob)
        .expect("t41 fatal frame plus trailing bytes write");

    // The first terminal event must be the 1002 protocol Close; the trailing
    // Ping is never decoded/answered because the fatal parse aborts the turn.
    let (code, reason) = expect_close(&mut ws, Duration::from_secs(10));
    let close_latency_ms = t_send.elapsed().as_millis();
    eprintln!("qa460-t41 close: code={code} reason={reason:?} close_latency_ms={close_latency_ms}");
    assert_eq!(
        code, 1002,
        "t41: fatal unmasked frame must arm Close(1002); got {code} reason={reason:?}"
    );
    assert!(
        reason.contains("protocol error"),
        "t41: terminal reason must be the fixed websocket protocol-error text; got {reason:?}"
    );

    // Deliberately no `ws.send_close(..)` and no `shutdown_write()`: time the
    // server FIN after the Close frame. R14 waits the full 2 s CLOSE_GRACE
    // (RED calibration ~1900-2100 ms); R15 client_protocol_aborted clears
    // wait_echo and exits on the flushed Close (GREEN ~ms).
    let eof_started = Instant::now();
    let trailing = ws
        .read_eof(Duration::from_secs(5))
        .expect("t41: clean EOF after terminal Close within 5 s");
    let eof_after_close_ms = eof_started.elapsed().as_millis();
    eprintln!(
        "qa460-t41 eof: eof_after_close_ms={eof_after_close_ms} trailing_bytes={}",
        trailing.len()
    );
    assert!(
        trailing.is_empty(),
        "t41: expected Close-then-FIN with no trailing raw bytes, got {} bytes",
        trailing.len()
    );
    assert!(
        eof_after_close_ms < 1000,
        "t41 R14 flush-speed tooth (coord QA R14 TARGET READY contract: < 1 s \
         inside the 2 s CLOSE_GRACE): FIN after Close took {eof_after_close_ms} ms \
         (R14 CLOSE_GRACE backstop measured exactly ~2000 ms in the preserved \
         calibration RED; R15 client_protocol_aborted must clear wait_echo and \
         return on the flushed Close)"
    );

    assert!(
        h.is_running(),
        "t41: serve exited after the fatal-parse session"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t41: serve stderr panic:\n{err_text}"
    );
    eprintln!(
        "qa460-t41 phase1 PASS: Close(1002, protocol error) close_latency_ms={close_latency_ms} \
         eof_after_close_ms={eof_after_close_ms} (<1000 ms coord contract, no 2 s grace hang)"
    );

    // --- R15 phase 2: split >16 KiB malformed tail with a residual kernel
    // queue (Codex R14 sole P2; Author R16 fix contract) -------------------
    // Phase 1's 30 B blob is fully consumed into the serve's userspace read
    // buffers before the abort, so the close is orderly. Here the fatal 7 B
    // prefix is written first and a 48 KiB non-frame tail is written as a
    // SECOND write; the tail exceeds the 16 KiB WS read budget and a residual
    // stays in the kernel receive queue when the fatal parse stops reading.
    // On the R15 product (ad422c75) the unread tail makes Linux
    // tcp_close() emit RST before the flushed Close(1002) reaches the peer
    // (calibration RED preserved under calib-t41-split-tail-r15base/).
    // R16 must flush Close, shutdown(Write) and run the bounded
    // drain_aborted_client so this phase observes a STRICT orderly Ok(0)
    // EOF: read_eof propagates ConnectionReset/TimedOut instead of swallowing
    // them (the attach.rs collector `_ => break` swallow is not replicated).
    drop(ws);
    let ticket2 = h.mint_ticket("qa460t41split");
    let mut ws2 =
        open_ws(port, "qa460t41split", Some(&ticket2), &origin).expect("t41b split-tail upgrade");
    assert_eq!(
        ws2.accept(),
        Some(RFC_ACCEPT),
        "t41b 101 Sec-WebSocket-Accept mismatch"
    );

    let t41b_send = Instant::now();
    ws2.send_raw_bytes(T41_SPLIT_FATAL_PREFIX)
        .expect("t41b fatal prefix write");
    let split_tail = vec![0x5a_u8; T41_SPLIT_TAIL_LEN];
    ws2.send_raw_bytes(&split_tail)
        .expect("t41b >16KiB split tail write");

    let (code2, reason2) = expect_close(&mut ws2, T41_SPLIT_CLOSE_TIMEOUT);
    let split_close_latency_ms = t41b_send.elapsed().as_millis();
    eprintln!(
        "qa460-t41b close: code={code2} reason={reason2:?} close_latency_ms={split_close_latency_ms} \
         prefix={}B tail={}B writes=2 split_gt_16kib=true",
        T41_SPLIT_FATAL_PREFIX.len(),
        T41_SPLIT_TAIL_LEN
    );
    assert_eq!(
        code2, 1002,
        "t41b: split-tail fatal parse must still arm Close(1002); got {code2} reason={reason2:?}"
    );
    assert!(
        reason2.contains("protocol error"),
        "t41b: terminal reason must be the fixed websocket protocol-error text; got {reason2:?}"
    );

    let split_eof_started = Instant::now();
    match ws2.read_eof(T41_SPLIT_EOF_TIMEOUT) {
        Ok(trailing2) => {
            let eof2_ms = split_eof_started.elapsed().as_millis();
            eprintln!(
                "qa460-t41b eof: strict Ok(0) orderly EOF eof_after_close_ms={eof2_ms} \
                 trailing_bytes={} (split tail {T41_SPLIT_TAIL_LEN}B)",
                trailing2.len()
            );
            assert!(
                trailing2.is_empty(),
                "t41b: expected Close-then-FIN with no trailing server bytes, got {} bytes: {:?}",
                trailing2.len(),
                lossy_preview(&trailing2, 256)
            );
            assert!(
                eof2_ms < 1000,
                "t41b: R16 flush + shutdown(Write) + drain ordering must preserve the fast \
                 orderly EOF contract; FIN after Close took {eof2_ms} ms"
            );
        }
        Err(error) => {
            panic!(
                "t41b: strict Ok(0) orderly EOF required after split >16KiB malformed tail \
                 (Codex R14 P2 / R16 drain contract); read_eof returned {:?}: {error} \
                 (close code={code2} reason={reason2:?}, close_latency_ms={split_close_latency_ms}, \
                 tail={T41_SPLIT_TAIL_LEN}B)",
                error.kind()
            );
        }
    }

    assert!(
        h.is_running(),
        "t41: serve exited after the split-tail fatal session"
    );
    let err_text = h.err_text();
    assert!(
        !err_text.contains("panicked"),
        "t41: serve stderr panic:\n{err_text}"
    );
    eprintln!(
        "qa460-t41 R15 PASS: phase1 30B fatal blob -> Close(1002) + strict EOF <1000ms; \
         phase2 split {T41_SPLIT_TAIL_LEN}B tail -> Close(1002) + strict Ok(0) orderly EOF <1000ms \
         (no RST/timeout swallow)"
    );
}
