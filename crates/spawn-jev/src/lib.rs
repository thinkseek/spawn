//! Jev System One judge and bounded HTTP/UDS endpoint health prober.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use spawn_core::observation::{Confidence, SemanticState};
use spawn_core::observe::{JudgeError, JudgeInput, Judgement, StateJudge};

/// Environment variable naming the local outbound UDS (`out.sock`).
pub const OUT_SOCK_ENV: &str = "SPAWN_OUT_SOCK";

const OUT_JEV_CALL_PATH: &str = "/out/v1/jev/call";
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024 + 64 * 1024;
const QUESTION: &str = "semantic_state";
const NEEDS_HUMAN: &str = "needs_human";
const DEFAULT_MODEL: &str = "jev-latest";

const INSTRUCTIONS: &str = "What is the semantic state of this coding agent session? \
Deterministic rules could not decide it; `ambiguity` says why. Read \
`screen_tail`, the agent's terminal as a person would see it, and `task`, \
what the agent was asked to do. An agent that ended its turn with a question \
or a request for a decision is BLOCKED, not WAITING. For a `perpetual: true` \
idle standby guardian sitting cleanly at a ready prompt (e.g. ❯), advisory \
closing notes, follow-up suggestions, or rhetorical/optional offers (e.g. \
'是否需要提修复单，请你决定') from an already-completed check are WAITING \
(standby), NOT BLOCKED; it is BLOCKED ONLY on an actual API/quota/auth error, \
interactive CLI modal/picker, or live tool/permission confirmation dialog. An \
agent stopped by an API, quota, rate-limit, or auth error (e.g. API Error, \
429, 503, quota usage limit, rate limit) or stuck on an interactive CLI prompt \
(e.g. Update available / enter continue · esc skip, Syntax theme: / \
onboarding picker, trust or permission dialog) is BLOCKED, not WAITING. \
Passive non-blocking status toasts above an idle ready prompt (e.g. 'Update \
installed · restart to apply') are NOT blocking modals and must NOT be \
classified as BLOCKED. An agent whose task is done and that says so is \
COMPLETED.";
const NEEDS_HUMAN_INSTRUCTIONS: &str = "Does this agent need a human to answer, decide, \
approve or fix something before it can continue its task?";

fn description(state: SemanticState) -> &'static str {
    match state {
        SemanticState::Working => "the agent is running a tool or a model turn",
        SemanticState::Waiting => {
            "the agent stopped cleanly at a ready prompt and waits for the next task"
        }
        SemanticState::Blocked => {
            "the agent is blocked on a permission dialog, human question, API/quota/auth error (429, 503, quota limit), or interactive CLI modal (update prompt, theme/onboarding picker); excludes passive 'Update installed · restart to apply' toasts and advisory closing notes or optional offers above an idle ready prompt on perpetual standby guardians"
        }
        SemanticState::Completed => "the task reached a terminal state",
        SemanticState::Unknown => "the evidence is not enough to decide",
    }
}

/// Return the System One endpoint URL for `base_url`.
pub fn endpoint(base_url: &str) -> String {
    format!("{}/v1/systemone", base_url.trim_end_matches('/'))
}

/// Build the JSON request body for one [`JudgeInput`] using `"jev-latest"`.
pub fn build_request(input: &JudgeInput) -> String {
    build_request_for(input, DEFAULT_MODEL)
}

fn build_request_for(input: &JudgeInput, model: &str) -> String {
    let j = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let state = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string());
    let criteria = SemanticState::ALL
        .iter()
        .map(|c| format!("{}:{}", j(c.key()), j(description(*c))))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"model\":{},\"state\":{state},\"questions\":{{\"{QUESTION}\":{{\"type\":\"choice\",\"instructions\":{},\"criteria\":{{{criteria}}}}},\"{NEEDS_HUMAN}\":{{\"type\":\"noul\",\"instructions\":{}}}}}}}",
        j(model),
        j(INSTRUCTIONS),
        j(NEEDS_HUMAN_INSTRUCTIONS),
    )
}

#[derive(Debug, Deserialize)]
struct Reply {
    answers: BTreeMap<String, Answer>,
}

#[derive(Debug, Deserialize)]
struct Answer {
    #[serde(default)]
    choice: Option<String>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    probabilities: BTreeMap<String, f64>,
    #[serde(default)]
    noul: Option<f64>,
}

/// Parse one Jev JSON response body into a validated [`Judgement`].
pub fn parse_reply(body: &str) -> Result<Judgement, JudgeError> {
    let reply: Reply = serde_json::from_str(body)
        .map_err(|e| JudgeError::Unavailable(format!("answer is not JSON: {e}")))?;
    let answer = reply
        .answers
        .get(QUESTION)
        .ok_or_else(|| JudgeError::Unavailable(format!("answer lacks {QUESTION}")))?;
    let key = answer
        .choice
        .as_deref()
        .or_else(|| {
            answer
                .probabilities
                .iter()
                .max_by(|l, r| l.1.total_cmp(r.1))
                .map(|(k, _)| k.as_str())
        })
        .ok_or_else(|| JudgeError::Unavailable("answer has no choice".into()))?;
    let state = SemanticState::from_key(key)
        .ok_or_else(|| JudgeError::Unavailable(format!("unknown state {key}")))?;
    let confidence = answer.confidence.map_or(Confidence::ZERO, |v| {
        Confidence::new(v).unwrap_or(Confidence::ZERO)
    });
    let probabilities = (!answer.probabilities.is_empty()).then(|| {
        SemanticState::ALL.map(|c| answer.probabilities.get(c.key()).copied().unwrap_or(0.0))
    });
    let yes = |name: &str| {
        reply
            .answers
            .get(name)
            .and_then(|a| a.noul)
            .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
    };
    Ok(Judgement {
        state,
        confidence,
        probabilities,
        needs_human: yes(NEEDS_HUMAN),
    })
}

/// Settings of the decision service.
#[derive(Debug, Clone)]
pub struct JevConfig {
    /// Base URL without a trailing slash.
    pub base_url: String,
    /// Optional local `out.sock` UNIX domain socket path.
    pub out_sock: Option<PathBuf>,
    /// Connect, write, and read timeout.
    pub timeout: Duration,
    /// Model named in every request.
    pub model: String,
}

impl JevConfig {
    /// Default timeout (15 s, longer than the relay's 12 s timeout).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

    /// Build an HTTP relay configuration for `base_url`.
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            out_sock: None,
            timeout: Self::DEFAULT_TIMEOUT,
            model: DEFAULT_MODEL.to_string(),
        }
    }

    /// Build an outbound UDS configuration targeting `path`.
    pub fn new_out_sock(path: impl Into<PathBuf>) -> Self {
        Self {
            base_url: String::new(),
            out_sock: Some(path.into()),
            timeout: Self::DEFAULT_TIMEOUT,
            model: DEFAULT_MODEL.to_string(),
        }
    }

    /// Construct a `JevConfig` using `lookup` for [`OUT_SOCK_ENV`].
    pub fn from_out_sock_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let raw = lookup(OUT_SOCK_ENV)?;
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| Self::new_out_sock(trimmed))
    }
}

/// Judge that queries Jev over HTTP or a local `out.sock` UDS.
#[derive(Debug, Clone)]
pub struct JevJudge {
    config: JevConfig,
}

impl JevJudge {
    /// Create a judge for `config`.
    pub fn new(config: JevConfig) -> Self {
        Self { config }
    }

    /// Create a judge routed through local `out.sock`.
    pub fn from_out_sock(path: impl Into<PathBuf>) -> Self {
        Self::new(JevConfig::new_out_sock(path))
    }
}

impl StateJudge for JevJudge {
    fn name(&self) -> &'static str {
        "jev"
    }

    fn judge(&self, input: &JudgeInput) -> Result<Judgement, JudgeError> {
        self.judge_within(input, self.config.timeout)
    }

    fn judge_within(&self, input: &JudgeInput, timeout: Duration) -> Result<Judgement, JudgeError> {
        let effective = self.config.timeout.min(timeout);
        if effective.is_zero() {
            return Err(JudgeError::Unavailable("judge deadline exhausted".into()));
        }
        let deadline = Instant::now() + effective;
        let body = build_request_for(input, &self.config.model);
        let text = match &self.config.out_sock {
            Some(path) => post_json_unix(path, &body, deadline),
            None => post_json(&endpoint(&self.config.base_url), &body, deadline),
        }
        .map_err(JudgeError::Unavailable)?;
        parse_reply(&text)
    }
}

/// Validate `path` before dialing `out.sock` (no symlink, must be socket, own UID, `0700` mask).
#[cfg(unix)]
pub fn validate_out_sock(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("out.sock path is empty".into());
    }
    let disp = path.display();
    let meta = std::fs::symlink_metadata(path).map_err(|e| format!("stat out.sock {disp}: {e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing out.sock {disp}: symlink is not allowed"));
    }
    if !meta.file_type().is_socket() {
        return Err(format!(
            "refusing out.sock {disp}: not a UNIX domain socket"
        ));
    }
    let expected_uid = rustix::process::geteuid().as_raw();
    if meta.uid() != expected_uid {
        return Err(format!(
            "refusing out.sock {disp}: uid {} does not match current user {expected_uid}",
            meta.uid()
        ));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "refusing out.sock {disp}: insecure permissions {mode:04o} (group/other bits set)"
        ));
    }
    Ok(())
}

/// Validate `path` before dialing `out.sock` (unsupported outside Unix).
#[cfg(not(unix))]
pub fn validate_out_sock(_path: &Path) -> Result<(), String> {
    Err("out.sock UDS transport requires Unix".into())
}

fn split_url(url: &str) -> Result<(String, u16, String), String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("only http:// endpoints are supported, not {url}"))?;
    let (authority, path) = rest
        .find('/')
        .map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
    let (host, port) = authority
        .rsplit_once(':')
        .map_or((authority, 80), |(h, p)| {
            (h, p.parse::<u16>().unwrap_or(80))
        });
    if host.is_empty() {
        return Err(format!("no host in {url}"));
    }
    Ok((host.to_string(), port, path.to_string()))
}

fn dechunk(body: &str) -> Result<String, String> {
    let (mut output, mut rest) = (String::new(), body);
    loop {
        let (size_line, tail) = rest.split_once("\r\n").ok_or("chunked body ends early")?;
        let size = usize::from_str_radix(size_line.trim(), 16)
            .map_err(|_| format!("bad chunk size {size_line:?}"))?;
        if size == 0 {
            return Ok(output);
        }
        let (chunk, after) = tail.split_at_checked(size).ok_or("chunk is truncated")?;
        output.push_str(chunk);
        rest = after
            .strip_prefix("\r\n")
            .ok_or("chunk misses its terminator")?;
    }
}

fn rem(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| "judge deadline exhausted".into())
}

fn resolve_addr(address: &str, deadline: Instant) -> Result<std::net::SocketAddr, String> {
    if let Ok(sa) = address.parse() {
        return Ok(sa);
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let owned = address.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(owned.to_socket_addrs().map(|mut it| it.next()));
    });
    match rx.recv_timeout(rem(deadline)?) {
        Ok(Ok(Some(sa))) => Ok(sa),
        Ok(Ok(None)) => Err(format!("resolve {address}: no address")),
        Ok(Err(e)) => Err(format!("resolve {address}: {e}")),
        Err(_) => Err("judge deadline exhausted".into()),
    }
}

fn post_json(url: &str, body: &str, deadline: Instant) -> Result<String, String> {
    let (host, port, path) = split_url(url)?;
    let address = format!("{host}:{port}");
    let socket = resolve_addr(&address, deadline)?;
    let stream = TcpStream::connect_timeout(&socket, rem(deadline)?)
        .map_err(|e| format!("connect {address}: {e}"))?;
    post_json_over_stream(stream, &host, &path, body, deadline, |s, t| {
        s.set_read_timeout(Some(t))
            .and_then(|()| s.set_write_timeout(Some(t)))
    })
}

#[cfg(unix)]
fn connect_unix_deadline(path: &Path, deadline: Instant) -> Result<UnixStream, String> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::{Errno, FdFlags, fcntl_setfd, ioctl_fionbio};
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket, sockopt};
    let label = path.display();
    let addr = SocketAddrUnix::new(path).map_err(|e| format!("connect out.sock {label}: {e}"))?;
    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None)
        .map_err(|e| format!("connect out.sock {label}: {e}"))?;
    fcntl_setfd(&fd, FdFlags::CLOEXEC)
        .and_then(|()| ioctl_fionbio(&fd, true))
        .map_err(|e| format!("connect out.sock {label}: {e}"))?;
    loop {
        let wait = rem(deadline)?;
        match connect(&fd, &addr) {
            Ok(()) => break,
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => std::thread::sleep(wait.min(Duration::from_millis(10))),
            Err(Errno::INPROGRESS) => {
                loop {
                    let ts = Timespec::try_from(rem(deadline)?).map_err(|_| "timeout overflow")?;
                    let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                    match poll(&mut fds, Some(&ts)) {
                        Ok(0) => return Err("judge deadline exhausted".into()),
                        Ok(_) => break,
                        Err(Errno::INTR) => {}
                        Err(e) => return Err(format!("connect out.sock {label}: {e}")),
                    }
                }
                match sockopt::socket_error(&fd) {
                    Ok(Ok(())) => break,
                    Ok(Err(e)) | Err(e) => return Err(format!("connect out.sock {label}: {e}")),
                }
            }
            Err(e) => return Err(format!("connect out.sock {label}: {e}")),
        }
    }
    let stream = UnixStream::from(fd);
    stream
        .set_nonblocking(false)
        .map_err(|e| format!("connect out.sock {label}: {e}"))?;
    Ok(stream)
}

#[cfg(unix)]
fn post_json_unix(path: &Path, body: &str, deadline: Instant) -> Result<String, String> {
    validate_out_sock(path)?;
    let stream = connect_unix_deadline(path, deadline)?;
    post_json_over_stream(
        stream,
        "spawn-out",
        OUT_JEV_CALL_PATH,
        body,
        deadline,
        |s, t| {
            s.set_read_timeout(Some(t))
                .and_then(|()| s.set_write_timeout(Some(t)))
        },
    )
}

#[cfg(not(unix))]
fn post_json_unix(_path: &Path, _body: &str, _deadline: Instant) -> Result<String, String> {
    Err("out.sock UDS transport requires Unix".into())
}

fn post_json_over_stream<S: Read + Write>(
    mut stream: S,
    host: &str,
    path: &str,
    body: &str,
    deadline: Instant,
    set_timeout: impl Fn(&S, Duration) -> std::io::Result<()>,
) -> Result<String, String> {
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (bytes, mut written) = (request.as_bytes(), 0);
    while written < bytes.len() {
        set_timeout(&stream, rem(deadline)?).map_err(|e| format!("set timeout: {e}"))?;
        let n = stream
            .write(&bytes[written..])
            .map_err(|e| format!("write request: {e}"))?;
        if n == 0 {
            return Err("write request: eof".into());
        }
        written += n;
    }
    stream.flush().map_err(|e| format!("write request: {e}"))?;

    let max = usize::try_from(MAX_RESPONSE_BYTES).unwrap_or(usize::MAX);
    let (mut raw, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        set_timeout(&stream, rem(deadline)?).map_err(|e| format!("set timeout: {e}"))?;
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("read response: {e}"))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n.min(max - raw.len())]);
        if raw.len() == max {
            return Err("response exceeded maximum size".into());
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let (head, payload) = text
        .split_once("\r\n\r\n")
        .ok_or("response has no header block")?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or("response has no status")?;
    let chunked = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body_text = if chunked {
        dechunk(payload)?
    } else {
        payload.to_string()
    };
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", body_text.trim()));
    }
    Ok(body_text)
}

/// Default bounded timeout (`1.5 s`) for model and judge endpoint health probes.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Reachability classification returned by [`probe_http_endpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointStatus {
    /// Accepted connection and returned HTTP `200..500`.
    Ok,
    /// Unreachable, timed out, malformed HTTP, or HTTP `5xx`.
    Unreachable,
    /// Empty, malformed, or unsupported endpoint URL.
    Invalid,
}

impl EndpointStatus {
    /// Stable lowercase identifier for logs and JSON diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unreachable => "unreachable",
            Self::Invalid => "invalid",
        }
    }

    /// Return `true` when the endpoint responded as healthy.
    #[must_use]
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Sanitized result of probing one HTTP or UNIX domain socket endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointHealth {
    /// Outcome of the probe.
    pub status: EndpointStatus,
    /// Sanitized target (`host:port` or `unix://<socket>`), or `"<invalid-endpoint>"`.
    pub target: String,
    /// HTTP status code if an HTTP response line arrived.
    pub http_status: Option<u16>,
    /// Elapsed round-trip probe duration in milliseconds.
    pub latency_ms: u64,
    /// Sanitized failure detail when unhealthy or invalid.
    pub detail: Option<String>,
}

impl EndpointHealth {
    fn build(
        status: EndpointStatus,
        target: impl Into<String>,
        started: Instant,
        http_status: Option<u16>,
        detail: Option<String>,
    ) -> Self {
        Self {
            status,
            target: target.into(),
            http_status,
            latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            detail,
        }
    }
}

fn has_bad_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn strip_scheme_ci<'a>(input: &'a str, scheme: &str) -> Option<&'a str> {
    input
        .get(..scheme.len())?
        .eq_ignore_ascii_case(scheme)
        .then(|| &input[scheme.len()..])
}

fn strip_qf(input: &str) -> &str {
    input.split(['?', '#']).next().unwrap_or("")
}

/// Sanitize a model or judge endpoint URL into a safe display target (`host:port` or `unix://<socket>`).
#[must_use]
pub fn sanitize_endpoint_target(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = strip_scheme_ci(trimmed, "unix://") {
        let sock = strip_qf(rest.split('|').next().unwrap_or("")).trim();
        return if sock.is_empty() || has_bad_chars(sock) {
            "<invalid-endpoint>".into()
        } else {
            format!("unix://{sock}")
        };
    }
    if let Some((rest, default_port)) = strip_scheme_ci(trimmed, "http://")
        .map(|r| (r, 80u16))
        .or_else(|| strip_scheme_ci(trimmed, "https://").map(|r| (r, 443u16)))
    {
        return parse_http_authority(rest, default_port)
            .map_or_else(|_| "<invalid-endpoint>".into(), |(h, p)| format!("{h}:{p}"));
    }
    "<invalid-endpoint>".into()
}

/// Probe an `http://` or `unix://` endpoint with a bounded HTTP/1.1 `GET` request.
#[must_use]
pub fn probe_http_endpoint(url: &str, timeout: Duration) -> EndpointHealth {
    let started = Instant::now();
    let timeout = if timeout.is_zero() {
        DEFAULT_PROBE_TIMEOUT
    } else {
        timeout
    };
    let (target, outcome) = match parse_probe_target(url) {
        Err((sanitized, reason)) => {
            return EndpointHealth::build(
                EndpointStatus::Invalid,
                sanitized,
                started,
                None,
                Some(reason),
            );
        }
        Ok(ProbeTarget::Http {
            host,
            port,
            path,
            display_target,
        }) => {
            let res = probe_tcp_http(&host, port, &path, &display_target, timeout, started);
            (display_target, res)
        }
        Ok(ProbeTarget::Unix {
            socket,
            path,
            display_target,
        }) => {
            let res = probe_unix_http(&socket, &path, &display_target, timeout, started);
            (display_target, res)
        }
    };
    match outcome {
        Ok(health) => health,
        Err(detail) => EndpointHealth::build(
            EndpointStatus::Unreachable,
            target,
            started,
            None,
            Some(detail),
        ),
    }
}

enum ProbeTarget {
    Http {
        host: String,
        port: u16,
        path: String,
        display_target: String,
    },
    Unix {
        socket: PathBuf,
        path: String,
        display_target: String,
    },
}

fn parse_http_authority(rest: &str, default_port: u16) -> Result<(String, u16), String> {
    let without_qf = strip_qf(rest);
    let authority = without_qf
        .find('/')
        .map_or(without_qf, |i| &without_qf[..i]);
    if has_bad_chars(authority) {
        return Err("endpoint authority contains invalid whitespace or control characters".into());
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, r)| r);
    if host_port.is_empty() {
        return Err("endpoint URL has no host".into());
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let close_idx = after_open
            .find(']')
            .ok_or("unclosed IPv6 host bracket in endpoint URL")?;
        if close_idx == 0 {
            return Err("empty IPv6 host in endpoint URL".into());
        }
        let trailing = &after_open[close_idx + 1..];
        let port = if trailing.is_empty() {
            default_port
        } else if let Some(p) = trailing.strip_prefix(':') {
            parse_valid_port(p)?
        } else {
            return Err("invalid port syntax after IPv6 host".into());
        };
        return Ok((host_port[..=close_idx + 1].to_string(), port));
    }
    if host_port.contains(['[', ']']) {
        return Err("unexpected bracket in endpoint host".into());
    }
    let (host, port) = match host_port.split_once(':') {
        Some((h, p)) => {
            if p.contains(':') {
                return Err("bare IPv6 hosts must be wrapped in square brackets".into());
            }
            (h, parse_valid_port(p)?)
        }
        None => (host_port, default_port),
    };
    if host.is_empty() {
        return Err("endpoint URL has no host".into());
    }
    Ok((host.to_string(), port))
}

fn parse_valid_port(raw: &str) -> Result<u16, String> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| "endpoint port is not a valid 1..=65535 integer".to_string())?;
    (port != 0)
        .then_some(port)
        .ok_or_else(|| "endpoint port 0 is not valid".into())
}

fn parse_probe_target(url: &str) -> Result<ProbeTarget, (String, String)> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(("<invalid-endpoint>".into(), "endpoint URL is empty".into()));
    }
    if let Some(rest) = strip_scheme_ci(trimmed, "unix://") {
        let (raw_sock, raw_path) = rest
            .split_once('|')
            .map_or((rest, None), |(s, p)| (s, Some(p)));
        let sock = strip_qf(raw_sock).trim();
        if sock.is_empty() || has_bad_chars(sock) {
            return Err((
                "<invalid-endpoint>".into(),
                "invalid unix:// socket path".into(),
            ));
        }
        let display_target = format!("unix://{sock}");
        let path = match raw_path {
            Some(raw) => {
                let clean = strip_qf(raw).trim();
                if has_bad_chars(clean) {
                    return Err((
                        display_target,
                        "unix:// probe path contains invalid characters".into(),
                    ));
                }
                normalize_probe_path(clean)
            }
            None => "/healthz".into(),
        };
        return Ok(ProbeTarget::Unix {
            socket: PathBuf::from(sock),
            path,
            display_target,
        });
    }
    if let Some(rest) = strip_scheme_ci(trimmed, "http://") {
        let (host, port) = parse_http_authority(rest, 80)
            .map_err(|reason| (sanitize_endpoint_target(trimmed), reason))?;
        let without_qf = strip_qf(rest);
        let raw_path = without_qf.find('/').map_or("", |i| &without_qf[i..]);
        let display_target = format!("{host}:{port}");
        if has_bad_chars(raw_path) {
            return Err((
                display_target,
                "endpoint URL path contains invalid characters".into(),
            ));
        }
        return Ok(ProbeTarget::Http {
            host,
            port,
            path: normalize_probe_path(raw_path),
            display_target,
        });
    }
    Err((
        sanitize_endpoint_target(trimmed),
        "only http:// and unix:// endpoints are supported for health probes".into(),
    ))
}

fn normalize_probe_path(raw_path: &str) -> String {
    if raw_path.is_empty() || raw_path == "/" {
        "/healthz".into()
    } else if raw_path.starts_with('/') {
        raw_path.into()
    } else {
        format!("/{raw_path}")
    }
}

fn remaining_timeout(timeout: Duration, started: Instant) -> Duration {
    timeout
        .checked_sub(started.elapsed())
        .filter(|d| !d.is_zero())
        .unwrap_or(Duration::from_millis(1))
}

fn probe_tcp_http(
    host: &str,
    port: u16,
    path: &str,
    display_target: &str,
    timeout: Duration,
    started: Instant,
) -> Result<EndpointHealth, String> {
    let addresses: Vec<_> = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| format!("resolve {display_target}: {e}"))?
        .collect();
    if addresses.is_empty() {
        return Err(format!("resolve {display_target}: no address"));
    }
    let (mut connected, mut last_error) = (None, None);
    for addr in addresses {
        let Some(rem) = timeout
            .checked_sub(started.elapsed())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_error = Some(e),
        }
    }
    let stream = connected.ok_or_else(|| {
        last_error.map_or_else(
            || format!("connect {display_target}: timed out"),
            |e| format!("connect {display_target}: {e}"),
        )
    })?;
    let rem = remaining_timeout(timeout, started);
    stream
        .set_read_timeout(Some(rem))
        .and_then(|()| stream.set_write_timeout(Some(rem)))
        .map_err(|e| format!("configure socket timeout on {display_target}: {e}"))?;
    probe_http_over_stream(stream, display_target, display_target, path, started)
}

#[cfg(unix)]
fn probe_unix_http(
    socket: &Path,
    path: &str,
    display_target: &str,
    timeout: Duration,
    started: Instant,
) -> Result<EndpointHealth, String> {
    validate_out_sock(socket)?;
    let stream =
        UnixStream::connect(socket).map_err(|e| format!("connect {display_target}: {e}"))?;
    let rem = remaining_timeout(timeout, started);
    stream
        .set_read_timeout(Some(rem))
        .and_then(|()| stream.set_write_timeout(Some(rem)))
        .map_err(|e| format!("configure socket timeout on {display_target}: {e}"))?;
    probe_http_over_stream(stream, "localhost", display_target, path, started)
}

#[cfg(not(unix))]
fn probe_unix_http(
    _socket: &Path,
    _path: &str,
    _display_target: &str,
    _timeout: Duration,
    _started: Instant,
) -> Result<EndpointHealth, String> {
    Err("unix:// endpoints require Unix".into())
}

fn probe_http_over_stream<S: Read + Write>(
    mut stream: S,
    host_header: &str,
    display_target: &str,
    path: &str,
    started: Instant,
) -> Result<EndpointHealth, String> {
    const MAX_STATUS_READ: usize = 4096;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nUser-Agent: spawn-preflight/1\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write probe request to {display_target}: {e}"))?;
    let (mut raw, mut chunk) = (Vec::new(), [0u8; 512]);
    while raw.len() < MAX_STATUS_READ {
        let cap = chunk.len().min(MAX_STATUS_READ - raw.len());
        match stream.read(&mut chunk[..cap]) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.contains(&b'\n') {
                    break;
                }
            }
            Err(e) if raw.is_empty() => {
                return Err(format!("read probe response from {display_target}: {e}"));
            }
            Err(_) => break,
        }
    }
    let status_line = String::from_utf8_lossy(&raw);
    let first_line = status_line.lines().next().unwrap_or("").trim();
    let code = first_line
        .strip_prefix("HTTP/")
        .and_then(|_| first_line.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .filter(|c| (100..600).contains(c));
    match code {
        Some(c) if (200..500).contains(&c) => Ok(EndpointHealth::build(
            EndpointStatus::Ok,
            display_target,
            started,
            Some(c),
            None,
        )),
        Some(c) => Ok(EndpointHealth::build(
            EndpointStatus::Unreachable,
            display_target,
            started,
            Some(c),
            Some(format!("endpoint returned HTTP {c}")),
        )),
        None => Err("endpoint closed or returned an invalid HTTP status line".into()),
    }
}

#[cfg(test)]
mod passive_toast_tests {
    use super::{INSTRUCTIONS, build_request, description};
    use spawn_core::observation::SemanticState;
    use spawn_core::observe::{ExecutionPhase, JudgeInput};
    use spawn_core::screen::ScreenState;

    #[test]
    fn prompt_excludes_passive_update_installed_toast_from_blocked() {
        assert!(INSTRUCTIONS.contains("Update installed"));
        assert!(description(SemanticState::Blocked).contains("Update installed"));
        let input = JudgeInput {
            session_id: "session_resident_ops".into(),
            ambiguity: Some(spawn_core::observation::Ambiguity::TurnStoppedIdle),
            screen: Some(ScreenState::Ready),
            turn: Some(spawn_core::observe::TurnFact::Stopped),
            phase: ExecutionPhase::Running,
            quiet_ms: Some(1000),
            progress_ms: Some(1000),
            engine: Some("claude".into()),
            perpetual: true,
            ..JudgeInput::default()
        };
        let req = build_request(&input);
        assert!(req.contains("\"perpetual\":true"));
        assert!(req.contains("NOT blocking modals"));
    }

    #[test]
    fn prompt_treats_perpetual_guardian_advisory_closing_notes_as_waiting() {
        assert!(INSTRUCTIONS.contains("perpetual: true"));
        assert!(INSTRUCTIONS.contains("advisory closing notes"));
        assert!(INSTRUCTIONS.contains("WAITING (standby), NOT BLOCKED"));
        assert!(description(SemanticState::Blocked).contains("advisory closing notes"));
        assert!(description(SemanticState::Blocked).contains("perpetual standby guardians"));
        let input = JudgeInput {
            session_id: "session_guardian_desktop".into(),
            ambiguity: Some(spawn_core::observation::Ambiguity::TurnStoppedIdle),
            screen: Some(ScreenState::Ready),
            turn: Some(spawn_core::observe::TurnFact::Stopped),
            phase: ExecutionPhase::Running,
            screen_tail: Some("检查完成。是否需要提修复单，请你决定。\n❯".into()),
            engine: Some("claude".into()),
            perpetual: true,
            ..JudgeInput::default()
        };
        let req = build_request(&input);
        assert!(req.contains("\"perpetual\":true"));
        assert!(req.contains("WAITING (standby), NOT BLOCKED"));
    }
}
