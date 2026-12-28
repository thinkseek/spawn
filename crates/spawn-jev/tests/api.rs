//! Black-box contract matrix for `spawn-jev`: request/reply codecs, TCP & UDS
//! (`out.sock`) HTTP/1.1 transport, endpoint health probing/sanitization, and
//! `jev-relay.py` parity.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use spawn_core::observation::{Confidence, SemanticState};
use spawn_core::observe::{ExecutionPhase, JudgeError, JudgeInput, StateJudge};
use spawn_jev::{
    EndpointStatus, JevConfig, JevJudge, OUT_SOCK_ENV, build_request, endpoint, parse_reply,
    probe_http_endpoint, sanitize_endpoint_target, validate_out_sock,
};

const ANSWER: &str = r#"{"answers":{"semantic_state":{"type":"choice","choice":"WORKING","confidence":0.8284565105428603,"probabilities":{"WORKING":0.8284565105428603,"WAITING":0.16},"none_probability":0.009251}},"usage":{"input_tokens":155,"output_tokens":0},"model":"StartLux-Decision-v1.1-9B-Instant"}"#;
const THREE_ANSWERS: &str = r#"{"model":"jev-1.14.0","answers":{"semantic_state":{"type":"choice","choice":"BLOCKED","confidence":0.77,"probabilities":{"WORKING":0.0,"WAITING":0.18,"BLOCKED":0.82,"COMPLETED":0.0,"UNKNOWN":0.0}},"needs_human":{"type":"noul","noul":0.96},"stuck":{"type":"noul","noul":0.22}},"usage":{"input_tokens":550,"output_tokens":98}}"#;

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = if Path::new("/tmp").is_dir() {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let path = base.join(format!(
            "spj-{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("mkdir");
        Self(path)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample_input() -> JudgeInput {
    JudgeInput {
        agent_id: "agent_one".into(),
        session_id: "session_one".into(),
        engine: Some(spawn_core::event::ENGINE.into()),
        phase: ExecutionPhase::Running,
        open_tools: 1,
        open_jobs: 0,
        oldest_job_ms: None,
        last_tool: Some("Bash".into()),
        permission_pending: false,
        screen: Some(spawn_core::screen::ScreenState::Busy),
        turn: None,
        last_error: None,
        evidence_seq: spawn_core::event::SessionSeq(1),
        ambiguity: None,
        quiet_ms: None,
        progress_ms: None,
        task: None,
        screen_tail: None,
        reply: None,
        perpetual: false,
    }
}

fn read_http<R: Read>(stream: &mut R) -> String {
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 512]);
    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head_end = end + 4;
            let cl = String::from_utf8_lossy(&buf[..head_end])
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")?
                        .trim()
                        .parse::<usize>()
                        .ok()
                })
                .unwrap_or(0);
            if buf.len() >= head_end + cl {
                break;
            }
        }
    }
    String::from_utf8(buf).expect("UTF-8 HTTP request")
}

fn http_reply(status: &str, body: &str, chunked: bool) -> String {
    if chunked {
        let (h, t) = body.split_at(body.len() / 2);
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{h}\r\n{:x}\r\n{t}\r\n0\r\n\r\n",
            h.len(),
            t.len()
        )
    } else {
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }
}

fn tcp_stub(
    status: &str,
    body: &'static str,
    chunked: bool,
) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let resp = http_reply(status, body, chunked);
    let handle = thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        let req = read_http(&mut s);
        s.write_all(resp.as_bytes()).expect("write");
        let _ = s.flush();
        req
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn request_reply_and_endpoint_contract() {
    assert_eq!(endpoint("http://host:1/"), "http://host:1/v1/systemone");
    let body = build_request(&sample_input());
    let v: Value = serde_json::from_str(&body).expect("JSON");
    assert_eq!(
        (&v["state"]["agent_id"], &v["model"]),
        (
            &serde_json::json!("agent_one"),
            &serde_json::json!("jev-latest")
        )
    );
    assert_eq!(
        (
            &v["questions"]["semantic_state"]["type"],
            &v["questions"]["needs_human"]["type"],
            v["questions"].get("stuck")
        ),
        (
            &serde_json::json!("choice"),
            &serde_json::json!("noul"),
            None
        )
    );
    let mut prev = 0;
    for state in SemanticState::ALL {
        let pos = body.find(&format!("\"{}\":", state.key())).expect("state");
        assert!(pos >= prev, "declaration order");
        prev = pos;
    }
    let blocked_desc = v["questions"]["semantic_state"]["criteria"]["BLOCKED"]
        .as_str()
        .expect("BLOCKED criteria");
    let instructions = v["questions"]["semantic_state"]["instructions"]
        .as_str()
        .expect("instructions");
    assert!(
        instructions.contains("429")
            && instructions.contains("quota usage limit")
            && instructions.contains("Update available")
            && instructions.contains("Syntax theme:")
            && blocked_desc.contains("API/quota/auth error")
            && blocked_desc.contains("CLI modal"),
        "prompt must classify API errors and CLI modals as BLOCKED: {instructions} / {blocked_desc}"
    );

    let j1 = parse_reply(ANSWER).expect("live answer");
    assert!(
        j1.state == SemanticState::Working && (j1.confidence.value() - 0.828_456_5).abs() < 1e-6
    );

    let j3 = parse_reply(THREE_ANSWERS).expect("three answers");
    assert!(
        j3.state == SemanticState::Blocked
            && (j3.probabilities.expect("dist")[2] - 0.82).abs() < 1e-9
    );
    assert_eq!(j3.needs_human, Some(0.96));

    let fb = parse_reply(
        r#"{"answers":{"semantic_state":{"probabilities":{"WORKING":0.2,"BLOCKED":0.7}}}}"#,
    )
    .expect("fallback");
    assert_eq!(
        (fb.state, fb.confidence),
        (SemanticState::Blocked, Confidence::ZERO)
    );
    assert!(matches!(
        parse_reply(r#"{"answers":{}}"#),
        Err(JudgeError::Unavailable(_))
    ));
}

#[test]
fn tcp_transport_and_probe_sanitization_matrix() {
    for chunked in [false, true] {
        let (base, h) = tcp_stub("200 OK", ANSWER, chunked);
        assert_eq!(
            JevJudge::new(JevConfig::new(&base))
                .judge(&sample_input())
                .expect("ok")
                .state,
            SemanticState::Working
        );
        assert!(
            h.join()
                .expect("join")
                .starts_with("POST /v1/systemone HTTP/1.1")
        );
    }

    let (base, h) = tcp_stub("503 Service Unavailable", r#"{"error":"loading"}"#, false);
    let JudgeError::Unavailable(msg) = JevJudge::new(JevConfig::new(&base))
        .judge(&sample_input())
        .expect_err("503");
    assert!(msg.contains("503") && msg.contains("loading"), "{msg}");
    h.join().expect("join");

    let one_s = Duration::from_secs(1);
    let (u200, h200) = tcp_stub("200 OK", r#"{"ok":true}"#, false);
    let p200 = probe_http_endpoint(&u200, one_s);
    assert!(h200.join().unwrap().starts_with("GET /healthz HTTP/1.1"));
    assert_eq!(
        (p200.status, p200.http_status, p200.detail),
        (EndpointStatus::Ok, Some(200), None)
    );

    let (u404, h404) = tcp_stub("404 Not Found", r#"{"error":"nope"}"#, false);
    let p404 = probe_http_endpoint(&format!("{u404}/custom?secret=NeverSent99"), one_s);
    let r404 = h404.join().unwrap();
    assert!(r404.starts_with("GET /custom HTTP/1.1") && !r404.contains("NeverSent99"));
    assert_eq!(
        (p404.status, p404.http_status),
        (EndpointStatus::Ok, Some(404))
    );

    let (u503, h503) = tcp_stub("503 Service Unavailable", "secret-LeakToken123", false);
    let p503 = probe_http_endpoint(&u503, one_s);
    let _ = h503.join();
    assert_eq!(
        (p503.status, p503.http_status),
        (EndpointStatus::Unreachable, Some(503))
    );
    assert!(
        !p503
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("LeakToken123")
    );

    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = closed.local_addr().expect("addr").port();
    drop(closed);
    assert!(
        JevJudge::new(JevConfig::new(&format!("http://127.0.0.1:{port}")))
            .judge(&sample_input())
            .is_err()
    );

    let p_sec = probe_http_endpoint(
        &format!("http://alice:Pass99@127.0.0.1:{port}/v1?api_key=Key88#Frag77"),
        one_s,
    );
    assert_eq!(
        (p_sec.status, p_sec.target.as_str()),
        (
            EndpointStatus::Unreachable,
            format!("127.0.0.1:{port}").as_str()
        )
    );
    let dbg = format!("{p_sec:?}");
    for tok in ["alice", "Pass99", "Key88", "Frag77"] {
        assert!(!dbg.contains(tok), "{dbg}");
    }
    assert_eq!(
        sanitize_endpoint_target("https://bob:Sec@host:8443/v1?t=1"),
        "host:8443"
    );
    assert_eq!(
        probe_http_endpoint("https://bob:Sec@host:8443/v1", one_s).status,
        EndpointStatus::Invalid
    );
    assert_eq!(sanitize_endpoint_target("sk-ant-raw"), "<invalid-endpoint>");
}

#[cfg(unix)]
#[test]
fn out_sock_validation_transport_and_probe_contract() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;

    let dir = TempDir::new("uds");
    assert!(validate_out_sock(&dir.0.join("missing.sock")).is_err());

    let reg = dir.0.join("reg");
    std::fs::write(&reg, b"x").expect("write");
    std::fs::set_permissions(&reg, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    assert!(
        validate_out_sock(&reg)
            .unwrap_err()
            .contains("not a UNIX domain socket")
    );

    let sock = dir.0.join("out.sock");
    let listener = UnixListener::bind(&sock).expect("bind uds");
    for bad in [0o640, 0o644, 0o660, 0o604, 0o666] {
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(bad)).expect("chmod");
        assert!(
            validate_out_sock(&sock)
                .unwrap_err()
                .contains("insecure permissions")
        );
    }
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    validate_out_sock(&sock).expect("0600 valid");

    let link = dir.0.join("link.sock");
    symlink(&sock, &link).expect("symlink");
    assert!(validate_out_sock(&link).unwrap_err().contains("symlink"));
    assert!(
        JevJudge::from_out_sock(&link)
            .judge(&sample_input())
            .is_err()
    );

    assert!(JevConfig::from_out_sock_lookup(|_| None).is_none());
    let mut vars = HashMap::from([(OUT_SOCK_ENV.to_string(), "   ".to_string())]);
    assert!(JevConfig::from_out_sock_lookup(|k| vars.get(k).cloned()).is_none());
    vars.insert(
        OUT_SOCK_ENV.to_string(),
        " /run/spawn/out.sock ".to_string(),
    );
    assert_eq!(
        JevConfig::from_out_sock_lookup(|k| vars.get(k).cloned())
            .unwrap()
            .out_sock
            .as_deref(),
        Some(Path::new("/run/spawn/out.sock"))
    );

    let srv = thread::spawn(move || {
        let mut reqs = Vec::new();
        for (status, body, chunked) in [
            ("200 OK", THREE_ANSWERS, false),
            ("200 OK", THREE_ANSWERS, true),
            (
                "502 Bad Gateway",
                r#"{"error":"relay: upstream down"}"#,
                false,
            ),
            ("200 OK", r#"{"ok":true}"#, false),
        ] {
            let (mut s, _) = listener.accept().expect("accept uds");
            reqs.push(read_http(&mut s));
            let _ = s.write_all(http_reply(status, body, chunked).as_bytes());
            let _ = s.flush();
        }
        reqs
    });

    let judge = JevJudge::from_out_sock(&sock);
    assert_eq!(
        judge.judge(&sample_input()).expect("plain").state,
        SemanticState::Blocked
    );
    assert_eq!(
        judge.judge(&sample_input()).expect("chunked").state,
        SemanticState::Blocked
    );
    let JudgeError::Unavailable(e502) = judge.judge(&sample_input()).expect_err("502");
    assert!(
        e502.contains("502") && e502.contains("upstream down"),
        "{e502}"
    );

    let probe = probe_http_endpoint(
        &format!("unix://{}|/healthz?token=UdsSec", sock.display()),
        Duration::from_secs(1),
    );
    assert_eq!(
        (probe.status, probe.http_status),
        (EndpointStatus::Ok, Some(200))
    );
    assert!(!format!("{probe:?}").contains("UdsSec"));

    let reqs = srv.join().expect("join uds");
    let (head, body) = reqs[0].split_once("\r\n\r\n").expect("http");
    let lh = head.to_ascii_lowercase();
    assert!(head.starts_with("POST /out/v1/jev/call HTTP/1.1\r\n"));
    assert!(lh.contains("host: spawn-out\r\n") && lh.contains("connection: close"));
    assert!(
        lh.contains(&format!("content-length: {}\r\n", body.len()))
            && !lh.contains("transfer-encoding:")
    );
    assert!(reqs[3].starts_with("GET /healthz HTTP/1.1") && !reqs[3].contains("UdsSec"));
}

#[test]
fn jev_relay_timeout_margin_and_self_test() {
    let script_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
    let relay = std::fs::read_to_string(script_dir.join("jev-relay.py")).expect("read relay");
    let relay_secs: u64 = relay
        .lines()
        .find_map(|l| l.strip_prefix("DEFAULT_TIMEOUT_SECS = "))
        .expect("DEFAULT_TIMEOUT_SECS")
        .trim()
        .parse()
        .expect("secs");
    assert!(JevConfig::new("http://127.0.0.1:8790").timeout.as_secs() >= relay_secs + 2);
    if let Ok(out) = Command::new("python3")
        .arg("-I")
        .arg(script_dir.join("jev-relay-test.py"))
        .output()
    {
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn judge_within_enforces_end_to_end_deadline_across_slow_chunks() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        let _ = read_http(&mut s);
        let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n{";
        if s.write_all(head.as_bytes()).is_ok() {
            let _ = s.flush();
            for _ in 0..8 {
                thread::sleep(Duration::from_millis(60));
                if s.write_all(b" ").is_err() {
                    break;
                }
                let _ = s.flush();
            }
        }
    });
    let started = std::time::Instant::now();
    let err = JevJudge::new(JevConfig::new(&format!("http://{addr}")))
        .judge_within(&sample_input(), Duration::from_millis(120))
        .expect_err("slow trickle must hit deadline");
    assert!(matches!(err, JudgeError::Unavailable(_)));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "elapsed {:?} exceeded deadline bound",
        started.elapsed()
    );
    let _ = srv.join();
}

#[cfg(unix)]
#[test]
fn judge_within_unix_nonblocking_connect_roundtrip_and_zero_deadline() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let dir = TempDir::new("jev-uds-dl");
    let sock = dir.0.join("out.sock");
    let listener = UnixListener::bind(&sock).expect("bind uds");
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let judge = JevJudge::from_out_sock(&sock);
    let zero_err = judge
        .judge_within(&sample_input(), Duration::ZERO)
        .expect_err("zero deadline must fail fast");
    assert!(matches!(zero_err, JudgeError::Unavailable(_)));

    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().expect("accept");
        let _ = read_http(&mut s);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ANSWER}",
            ANSWER.len()
        );
        let _ = s.write_all(resp.as_bytes());
    });
    let j = judge
        .judge_within(&sample_input(), Duration::from_secs(2))
        .expect("uds nonblocking connect succeeds");
    assert_eq!(j.state, SemanticState::Working);
    let _ = srv.join();
}
