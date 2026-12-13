//! Zero-invasion global Herdr (`herdr-core` / `spawn-hc`) discovery and control client.
//!
//! Connects directly to any `herdr-core` UDS socket without filtering by
//! `spawn_owner` labels, letting Spawn discover, capture styled VT snapshots
//! (via passive `terminal.attach(observe: true)` with plain-text fallback), drive
//! via a single [`TuiAction`] interface guarded by optimistic pre-flight screen
//! digests, interrupt, and wait on both Spawn-managed and external/human terminals.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead as _, Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_core::agent_events::{
    AgentEngine, CanonicalEventKey, EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind,
    FusedEventsReport, SessionDiscoveryStatus, SummaryInput, TerminalTelemetrySummary,
    fuse_all_agent_events, parse_session_lines, slice_events_after_key,
    summarize_agent_observability,
};
use spawn_core::port::{AgentReading, AgentStatus, KeyGuard, KeySendError, TerminalError};
use spawn_core::tui::{
    DiscoveredTerminal, ExitCause, InterruptOutcome, InterruptReport, KeyChord, KeyChordSequence,
    RawPlainSnapshot, RawStyledSnapshot, ScreenGuard, SnapshotObservation, TerminalAddress,
    TerminalLiveState, TerminalOrigin, TuiAction, TuiActionOutcome, TuiSnapshot, WaitOutcome,
    WaitReason, is_reserved_spawn_label,
};

use crate::herdr_witness::{OscStatus, ProcSnapshot, inspect_process_tree_in, observe_in};
use crate::session_discovery::{
    MAX_SESSION_READ_BYTES, discover_session_cached_in, read_session_tail_lines,
};

const CALL_LIMIT: Duration = Duration::from_secs(10);
const CAPTURE_LIMIT: Duration = Duration::from_secs(15);
const WRITE_LIMIT: Duration = Duration::from_secs(20);
const WAIT_BUFFER: Duration = Duration::from_secs(5);

const WIRE_HEADER_LEN: usize = 9;
const WIRE_DATA: u8 = 0;
const WIRE_CREDIT: u8 = 1;
const WIRE_CLOSE: u8 = 2;
const WIRE_RESIZE: u8 = 3;
const MAX_WIRE_PAYLOAD: usize = 16 << 20;
const MAX_PAINT_BYTES: usize = 2 << 20;
const MAX_HELLO_LINE_BYTES: usize = 64 * 1024;

/// R7 P2-7: bounded blocking write budget for the Drop-time tail + WIRE_CLOSE
/// flush. A peer that never reads must not pin the session thread (or the
/// test runner) in an unbounded blocking `write_all`; the helper honors this
/// deadline via per-write `SO_SNDTIMEO` and a remaining-time check.
const DROP_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

/// R7 P2-8: once the write cursor has advanced past this many bytes and the
/// unsent remainder is at most half of the accumulated outbound buffer,
/// compact the written prefix out of `outbound` so sustained partial writes
/// (many queue_credit calls interleaved with slow flushes) cannot grow the
/// buffer without bound.
const OUTBOUND_COMPACT_THRESHOLD: usize = 4096;

/// Maximum number of UTF-8 chars copied from an untrusted attach reply or
/// core refusal into a [`GlobalHerdrError`] message. Error strings are logged
/// and may be forwarded to the browser, so malformed/oversized replies must
/// never produce unbounded or raw-payload error text.
const ATTACH_ERROR_TEXT_MAX_CHARS: usize = 256;
/// Maximum chars kept from a JSON-RPC refusal `data.kind` token.
const ATTACH_ERROR_KIND_MAX_CHARS: usize = 64;

/// Escape the C0 control characters and DEL in a single-line attach text so
/// that a terminal/engine reply embedded in a JSON error or a browser line
/// cannot carry raw newlines, carriage returns, tabs or ESC sequences that
/// forge log lines or terminal control. The common controls use their
/// backslash escapes; every other control (and DEL) uses `\u00xx`. All other
/// Unicode scalar values (including multi-byte UTF-8 and printable ASCII)
/// pass through unchanged. The output is itself a single line with no raw
/// control bytes.
fn escape_single_line_controls(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other if (other as u32) < 0x20 || other == '\u{7f}' => {
                let _ = write!(&mut escaped, "\\u{:04x}", other as u32);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

/// Redact credentials, escape line/control characters, then truncate to at
/// most `max_chars` Unicode scalar values on a char boundary, appending an
/// ASCII `...` marker when something was dropped. Bounding is applied to the
/// ESCAPED form so an expanded control escape (`\u001b` is 6 chars) counts
/// against the same budget and the returned text can never contain a raw
/// control byte or an obvious credential.
fn bounded_attach_text(text: &str, max_chars: usize) -> String {
    let redacted = spawn_core::redact::redact(text);
    let escaped = escape_single_line_controls(&redacted);
    let mut chars = escaped.chars();
    let kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut bounded = kept;
        bounded.push_str("...");
        bounded
    } else {
        kept
    }
}

/// Visibility filter applied to global Herdr terminal discovery and snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryScope {
    /// Include both Spawn-managed and external/human terminals.
    All,
    /// Restrict visibility strictly to Spawn-managed terminals (`spawn_owner` + `spawn_terminal`).
    SpawnManagedOnly,
}

/// Closed error classification returned by [`HerdrGlobalClient`] and [`SocketScope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalErrorKind {
    /// Target terminal or socket resource was not found.
    NotFound,
    /// Caller supplied invalid parameters, terminal address, or reserved label key.
    InvalidParams,
    /// Caller lacks permission to access an external non-Spawn terminal.
    ForbiddenExternal,
    /// Optimistic [`ScreenGuard`] did not match the live screen digest.
    GuardMismatch,
    /// Guarded write refused because fidelity was [`spawn_core::tui::SnapshotFidelity::PlainTextOnly`].
    UnobservableSelection,
    /// Terminal state prevents the requested operation (`blocked`, `status_mismatch`, `finished`, `busy`).
    StateConflict,
    /// Bare terminal address matched multiple live Herdr control sockets.
    AmbiguousAddress,
    /// Daemon control socket was unreachable, timed out, or unavailable.
    Unavailable,
    /// Unexpected daemon, protocol, or internal failure.
    Internal,
}

/// Typed error returned by [`HerdrGlobalClient`] and [`SocketScope`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalHerdrError {
    /// Machine-readable closed error classification.
    pub kind: GlobalErrorKind,
    /// Human-readable diagnostic message.
    pub message: String,
}

impl GlobalHerdrError {
    /// Constructs a [`GlobalHerdrError`] from its classification and detail message.
    pub fn new(kind: GlobalErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for GlobalHerdrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GlobalHerdrError {}

impl From<GlobalHerdrError> for TerminalError {
    fn from(err: GlobalHerdrError) -> Self {
        Self(err.message)
    }
}

#[derive(Debug)]
enum RpcFailure {
    Refused { kind: String, message: String },
    ConnectUnreachable(GlobalHerdrError),
    Other(GlobalHerdrError),
}

impl RpcFailure {
    fn into_error(self, method: &str) -> GlobalHerdrError {
        match self {
            Self::Refused { kind, message } => {
                // R4 P2-4: classify from the RAW kind token first (the closed
                // mapping must see the exact protocol value), then bound and
                // sanitize both strings for the forwarded diagnostic. The
                // helpers redact credentials, escape C0/DEL controls (so a
                // mock or compromised daemon cannot inject newlines/ESC into
                // logs or browser lines) and truncate on char boundaries.
                let mapped = match kind.as_str() {
                    "not_found" | "machine_unknown" => GlobalErrorKind::NotFound,
                    "invalid_params" => GlobalErrorKind::InvalidParams,
                    "blocked" | "status_mismatch" | "finished" | "busy" => {
                        GlobalErrorKind::StateConflict
                    }
                    "unavailable" | "timeout" => GlobalErrorKind::Unavailable,
                    _ => GlobalErrorKind::Internal,
                };
                let kind_text = bounded_attach_text(&kind, ATTACH_ERROR_KIND_MAX_CHARS);
                let message_text = bounded_attach_text(&message, ATTACH_ERROR_TEXT_MAX_CHARS);
                GlobalHerdrError::new(
                    mapped,
                    format!("herdr-core {method} refused ({kind_text}): {message_text}"),
                )
            }
            Self::ConnectUnreachable(err) | Self::Other(err) => err,
        }
    }

    fn is_transient_missing(&self) -> bool {
        matches!(
            self,
            Self::Refused { kind, .. } if matches!(kind.as_str(), "not_found" | "machine_unknown" | "finished")
        )
    }

    fn is_not_found(&self) -> bool {
        matches!(
            self,
            Self::Refused { kind, .. } if matches!(kind.as_str(), "not_found" | "machine_unknown")
        )
    }
}

/// Process environment inputs controlling global `herdr-core` socket resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HerdrDiscoveryEnv {
    /// Explicit socket path override from `HC_SOCKET` (when non-empty).
    pub hc_socket: Option<PathBuf>,
    /// User runtime base directory from `$XDG_RUNTIME_DIR`.
    pub xdg_runtime_dir: Option<PathBuf>,
}

/// Target set of `herdr-core` UDS sockets resolved for global discovery or routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketScope {
    /// Explicit single control socket (`--socket` or `HC_SOCKET`).
    Explicit(PathBuf),
    /// Automatically discovered candidate sockets from standard Herdr runtime directories.
    Discovered(Vec<PathBuf>),
}

impl SocketScope {
    /// Resolves `explicit` socket path, falling back to `env.hc_socket` (`HC_SOCKET`),
    /// or else scanning [`HerdrGlobalClient::default_sockets`].
    pub fn resolve(
        explicit: Option<&Path>,
        env: &HerdrDiscoveryEnv,
    ) -> Result<Self, GlobalHerdrError> {
        if let Some(path) = explicit {
            if path.as_os_str().is_empty() {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::InvalidParams,
                    "invalid_params: --socket path must not be empty",
                ));
            }
            return Ok(Self::Explicit(path.to_path_buf()));
        }
        if let Some(env_sock) = env.hc_socket.as_ref().filter(|v| !v.as_os_str().is_empty()) {
            return Ok(Self::Explicit(env_sock.clone()));
        }
        Ok(Self::Discovered(HerdrGlobalClient::default_sockets(
            env.xdg_runtime_dir.as_deref(),
        )?))
    }
}

/// Synchronous, zero-invasion client over a `herdr-core` / `spawn-hc` UDS socket.
#[derive(Debug, Clone)]
pub struct HerdrGlobalClient {
    socket: PathBuf,
}

impl HerdrGlobalClient {
    /// Connects subsequent calls to the `herdr-core` UDS endpoint at `socket`.
    pub fn at_socket(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    /// Configured UDS socket path.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Scans `runtime_dir` for live `herdr-core` control sockets (`*.sock`, excluding
    /// `*.holder.sock` and `*.holder.<id>.sock`), sorted deterministically by path.
    pub fn discover_sockets_in(runtime_dir: &Path) -> Result<Vec<PathBuf>, GlobalHerdrError> {
        let entries = match std::fs::read_dir(runtime_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::Internal,
                    format!("read herdr runtime dir {}: {err}", runtime_dir.display()),
                ));
            }
        };
        let mut sockets = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| {
                GlobalHerdrError::new(
                    GlobalErrorKind::Internal,
                    format!("iterate herdr runtime dir {}: {err}", runtime_dir.display()),
                )
            })?;
            let path = entry.path();
            let is_sock = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sock"));
            if is_sock && !is_holder_socket(&path) {
                sockets.push(path);
            }
        }
        sockets.sort();
        Ok(sockets)
    }

    /// Discovers candidate `herdr-core` UDS sockets from standard runtime locations
    /// (`$XDG_RUNTIME_DIR/herdr-core` and `/run/user/<uid>/herdr-core`).
    pub fn default_sockets(
        xdg_runtime_dir: Option<&Path>,
    ) -> Result<Vec<PathBuf>, GlobalHerdrError> {
        let mut dirs = Vec::new();
        if let Some(xdg) = xdg_runtime_dir.filter(|v| !v.as_os_str().is_empty()) {
            dirs.push(xdg.join("herdr-core"));
        }
        let run_user = PathBuf::from(format!("/run/user/{}/herdr-core", crate::current_uid()));
        if !dirs.contains(&run_user) {
            dirs.push(run_user);
        }
        let mut sockets = Vec::new();
        for dir in dirs {
            for sock in Self::discover_sockets_in(&dir)? {
                if !sockets.contains(&sock) {
                    sockets.push(sock);
                }
            }
        }
        sockets.sort();
        Ok(sockets)
    }

    /// Discovers terminals across every socket in `scope` honoring `visibility`.
    ///
    /// For [`SocketScope::Explicit`], fails closed if the socket is unreachable.
    /// For [`SocketScope::Discovered`], stale sockets returning `NotFound` or
    /// `ConnectionRefused` on connect are ignored while RPC/protocol failures still
    /// fail closed. Results are sorted deterministically by terminal `address`.
    pub fn discover_in_scope(
        scope: &SocketScope,
        include_exited: bool,
        visibility: DiscoveryScope,
    ) -> Result<Vec<DiscoveredTerminal>, GlobalHerdrError> {
        match scope {
            SocketScope::Explicit(sock) => {
                Self::at_socket(sock).discover_scoped(include_exited, visibility)
            }
            SocketScope::Discovered(socks) => {
                let mut merged = Vec::new();
                for sock in socks {
                    match Self::at_socket(sock).discover_raw(include_exited, visibility) {
                        Ok(items) => merged.extend(items),
                        Err(RpcFailure::ConnectUnreachable(_)) => {}
                        Err(err) => return Err(err.into_error("terminal.list")),
                    }
                }
                merged.sort_by(|a, b| a.address.cmp(&b.address));
                Ok(merged)
            }
        }
    }

    /// Resolves the [`HerdrGlobalClient`] owning `address` within `scope`.
    ///
    /// Fails closed on malformed addresses (`InvalidParams`), missing terminals
    /// (`NotFound`), or bare addresses claimed by multiple sockets (`AmbiguousAddress`).
    pub fn client_for_address(
        scope: &SocketScope,
        address: &str,
    ) -> Result<Self, GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        match scope {
            SocketScope::Explicit(sock) => Ok(Self::at_socket(sock)),
            SocketScope::Discovered(socks) => {
                if socks.is_empty() {
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::NotFound,
                        format!(
                            "not_found: no live herdr-core socket found for terminal {address}"
                        ),
                    ));
                }
                let mut matches = Vec::new();
                for sock in socks {
                    let client = Self::at_socket(sock);
                    match client.call_rpc_raw(
                        "terminal.get",
                        &json!({ "terminal": address }),
                        CALL_LIMIT,
                    ) {
                        Ok(_) => matches.push(client),
                        Err(RpcFailure::ConnectUnreachable(_)) => {}
                        Err(err) if err.is_not_found() => {}
                        Err(err) => return Err(err.into_error("terminal.get")),
                    }
                }
                match matches.len() {
                    0 => Err(GlobalHerdrError::new(
                        GlobalErrorKind::NotFound,
                        format!(
                            "not_found: terminal {address} not found on any live herdr-core socket"
                        ),
                    )),
                    1 => Ok(matches.into_iter().next().expect("checked length 1")),
                    _ => Err(GlobalHerdrError::new(
                        GlobalErrorKind::AmbiguousAddress,
                        format!(
                            "ambiguous_address: terminal {address} exists on multiple herdr-core sockets; specify --socket <path>"
                        ),
                    )),
                }
            }
        }
    }

    /// Read-only probe checking whether `address` is owned by this Herdr socket
    /// before dispatching a non-idempotent mutation. Returns `Ok(true)` if
    /// `terminal.get` succeeds, `Ok(false)` if the socket is unreachable
    /// (`NotFound`/`ConnectionRefused`) or refuses with `not_found`, and `Err`
    /// on protocol/timeout/other errors.
    pub fn probe_address(&self, address: &str) -> Result<bool, GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        match self.call_rpc_raw("terminal.get", &json!({ "terminal": address }), CALL_LIMIT) {
            Ok(_) => Ok(true),
            Err(RpcFailure::ConnectUnreachable(_)) => Ok(false),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(err.into_error("terminal.get")),
        }
    }

    /// Lightweight existence + visibility gate for the WebSocket observe path
    /// (issue #452 PR 2A): one `terminal.get`, then the same Spawn-managed label
    /// rule [`HerdrGlobalClient::snapshot_scoped`] applies before reading a
    /// screen. Unlike a snapshot this captures no VT, so ticket minting and
    /// the upgrade handshake pay only the metadata round trip.
    pub fn check_observe_allowed(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<(), GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        let info = self.call_rpc("terminal.get", &json!({ "terminal": address }), CALL_LIMIT)?;
        if visibility == DiscoveryScope::SpawnManagedOnly {
            let origin = TerminalOrigin::from_labels(&parse_labels(&info["labels"]));
            if !matches!(origin, TerminalOrigin::SpawnManaged { .. }) {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::ForbiddenExternal,
                    format!(
                        "forbidden: read-only viewer cannot observe external terminal {address}"
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Authorization + controllability gate for a native interactive attach
    /// (ttyd-style direct input).
    ///
    /// Runs the same existence/visibility check as
    /// [`Self::check_observe_allowed`] and additionally refuses carriers whose
    /// labels mark `spawn.control = "observe_only"` (bare host `proc-*`
    /// processes with no controllable PTY input channel). The ticket endpoint
    /// maps this refusal to HTTP 409; the caller's role mutation check
    /// (`principal.can_mutate()`) is enforced separately in `spawn-cli`.
    pub fn check_interactive_allowed(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<(), GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        let info = self.call_rpc("terminal.get", &json!({ "terminal": address }), CALL_LIMIT)?;
        let labels = parse_labels(&info["labels"]);
        if visibility == DiscoveryScope::SpawnManagedOnly
            && !matches!(
                TerminalOrigin::from_labels(&labels),
                TerminalOrigin::SpawnManaged { .. }
            )
        {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::ForbiddenExternal,
                format!(
                    "forbidden: read-only viewer cannot interact with external terminal {address}"
                ),
            ));
        }
        if labels.get("spawn.control").map(String::as_str) == Some("observe_only") {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::StateConflict,
                format!("observe_only: terminal {address} has no controllable input channel"),
            ));
        }
        Ok(())
    }

    /// Discovers every terminal visible on this `herdr-core` (and federated peers)
    /// without applying any `spawn_owner` label filter.
    pub fn discover_all(
        &self,
        include_exited: bool,
    ) -> Result<Vec<DiscoveredTerminal>, GlobalHerdrError> {
        self.discover_scoped(include_exited, DiscoveryScope::All)
    }

    /// Discovers terminals visible on this `herdr-core` honoring `visibility` before
    /// reading any terminal screen.
    pub fn discover_scoped(
        &self,
        include_exited: bool,
        visibility: DiscoveryScope,
    ) -> Result<Vec<DiscoveredTerminal>, GlobalHerdrError> {
        self.discover_raw(include_exited, visibility)
            .map_err(|err| err.into_error("terminal.list"))
    }

    fn discover_raw(
        &self,
        include_exited: bool,
        visibility: DiscoveryScope,
    ) -> Result<Vec<DiscoveredTerminal>, RpcFailure> {
        let listed = self.call_rpc_raw(
            "terminal.list",
            &json!({ "all": include_exited }),
            CALL_LIMIT,
        )?;
        let Some(items) = listed["terminals"].as_array() else {
            return Err(RpcFailure::Other(GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("terminal.list missing terminals array: {listed}"),
            )));
        };
        let procs = ProcSnapshot::capture();
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if let Some(entry) = self.build_discovered_terminal(item, visibility, &procs)? {
                out.push(entry);
            }
        }
        Ok(out)
    }

    fn build_discovered_terminal(
        &self,
        item: &Value,
        visibility: DiscoveryScope,
        procs: &ProcSnapshot,
    ) -> Result<Option<DiscoveredTerminal>, RpcFailure> {
        let Some(address) = item["address"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return Err(RpcFailure::Other(GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("terminal.list item missing non-empty address: {item}"),
            )));
        };
        let labels = parse_labels(&item["labels"]);
        let origin = TerminalOrigin::from_labels(&labels);
        if visibility == DiscoveryScope::SpawnManagedOnly
            && !matches!(origin, TerminalOrigin::SpawnManaged { .. })
        {
            return Ok(None);
        }
        let machine = split_machine(&address);
        let state = parse_live_state(item).map_err(RpcFailure::Other)?;
        let pid = match state {
            TerminalLiveState::Live { pid } => pid,
            TerminalLiveState::Exited { .. } => None,
        };
        let is_live = matches!(state, TerminalLiveState::Live { .. });
        let osc_status = OscStatus::from_json(&item["status"]);
        let reading = if is_live && machine.is_none() {
            // `lines: 0` reads only the visible screen so discovery never scrolls alt-screen TUIs.
            match self.call_rpc_raw(
                "terminal.read",
                &json!({ "terminal": address, "lines": 0 }),
                CAPTURE_LIMIT,
            ) {
                Ok(read) => resolve_reading_in(
                    procs,
                    pid,
                    read["text"].as_str().unwrap_or_default(),
                    osc_status.as_ref(),
                ),
                Err(err) if err.is_transient_missing() => osc_status
                    .as_ref()
                    .map_or_else(crate::herdr_witness::no_agent, osc_fallback_reading),
                Err(err) => return Err(RpcFailure::Other(err.into_error("terminal.read"))),
            }
        } else {
            osc_status
                .as_ref()
                .map_or_else(crate::herdr_witness::no_agent, osc_fallback_reading)
        };

        let engine_hint = reading.agent.as_deref().and_then(AgentEngine::generic);
        let (session, telemetry) = build_terminal_telemetry_in(
            procs,
            is_live,
            machine.is_none(),
            pid,
            engine_hint.as_ref(),
        );

        Ok(Some(DiscoveredTerminal {
            address,
            machine,
            name: item["name"].as_str().map(str::to_string),
            origin,
            state,
            cwd: item["cwd"].as_str().unwrap_or_default().to_string(),
            title: item["title"].as_str().unwrap_or_default().to_string(),
            argv: item["argv"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            labels,
            cols: u16::try_from(item["cols"].as_u64().unwrap_or(0)).unwrap_or(0),
            rows: u16::try_from(item["rows"].as_u64().unwrap_or(0)).unwrap_or(0),
            agent: reading.agent,
            agent_status: reading.status,
            session,
            telemetry,
            turn: item["turn"].as_u64().unwrap_or(0),
            keep: item["keep"].as_bool().unwrap_or(false),
        }))
    }

    /// Captures a structured [`TuiSnapshot`] across any local or federated terminal.
    pub fn snapshot(&self, address: &str) -> Result<TuiSnapshot, GlobalHerdrError> {
        self.snapshot_scoped(address, DiscoveryScope::All)
    }

    /// Captures a structured [`TuiSnapshot`] while enforcing `visibility` before reading
    /// any terminal screen buffer.
    ///
    /// Returns [`GlobalErrorKind::ForbiddenExternal`] when `visibility` is
    /// [`DiscoveryScope::SpawnManagedOnly`] and the target terminal lacks Spawn labels.
    pub fn snapshot_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<TuiSnapshot, GlobalHerdrError> {
        let procs = ProcSnapshot::capture();
        let (snap, _, _, _, _) =
            self.capture_snapshot_meta_in(&procs, address, visibility, "snapshot")?;
        Ok(snap)
    }

    /// Resolves a terminal's [`TerminalOrigin`] while enforcing `visibility` before
    /// reading any screen buffer or PG state (`ForbiddenExternal` for external
    /// terminals under [`DiscoveryScope::SpawnManagedOnly`]).
    pub fn terminal_origin_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<TerminalOrigin, GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        let info = self.call_rpc("terminal.get", &json!({ "terminal": address }), CALL_LIMIT)?;
        let origin = TerminalOrigin::from_labels(&parse_labels(&info["labels"]));
        if visibility == DiscoveryScope::SpawnManagedOnly
            && !matches!(origin, TerminalOrigin::SpawnManaged { .. })
        {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::ForbiddenExternal,
                format!("forbidden: read-only viewer cannot inspect external terminal {address}"),
            ));
        }
        Ok(origin)
    }

    /// Captures a structured [`TuiSnapshot`] alongside the terminal's [`TerminalOrigin`]
    /// in a single pass while enforcing `visibility`.
    pub fn inspect_terminal_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<(TuiSnapshot, TerminalOrigin), GlobalHerdrError> {
        let procs = ProcSnapshot::capture();
        let (snap, origin, _, _, _) =
            self.capture_snapshot_meta_in(&procs, address, visibility, "inspect")?;
        Ok((snap, origin))
    }

    /// Returns incremental fused events strictly newer than `after_key` (or newest
    /// `limit` events with `cursor_reset = true` when `after_key` is absent/unknown),
    /// alongside structured `/proc` telemetry and the `AgentObservabilitySummary`
    /// record.
    pub fn events_scoped_since(
        &self,
        address: &str,
        visibility: DiscoveryScope,
        limit: usize,
        after_key: Option<&str>,
    ) -> Result<FusedEventsReport, GlobalHerdrError> {
        let procs = ProcSnapshot::capture();
        let (snap, _origin, pid, is_live, has_osc) =
            self.capture_snapshot_meta_in(&procs, address, visibility, "inspect")?;
        let herdr_events = herdr_events_from_snapshot(&snap, is_live);
        let engine = snap.agent().map(str::to_string);
        let engine_hint = snap.agent().and_then(AgentEngine::generic);
        let is_local = split_machine(snap.address()).is_none();
        let process_tree = if is_live && is_local {
            pid.and_then(|p| inspect_process_tree_in(&procs, p))
        } else {
            None
        };
        let (session, discovery_status, session_events) = collect_session_events_in(
            &procs,
            is_live,
            is_local,
            pid,
            engine_hint.as_ref(),
            snap.address(),
        );
        let full_events = fuse_all_agent_events(herdr_events, session_events, Vec::new());
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok());
        let summary = summarize_agent_observability(&SummaryInput {
            events: &full_events,
            is_live,
            agent_status: snap.agent_status(),
            active_rule: snap.rule(),
            has_osc_signal: has_osc,
            process_tree: process_tree.as_ref(),
            discovery_status,
            now_ms,
        });
        let (events, latest_key, truncated, cursor_reset) =
            slice_events_after_key(full_events, after_key, limit.clamp(1, 1000));
        let fidelity = if events
            .iter()
            .any(|ev| ev.fidelity == EventFidelity::SessionEnriched)
            || summary
                .sources_observed
                .contains(&spawn_core::agent_events::ObservabilitySource::NativeSession)
        {
            EventFidelity::SessionEnriched
        } else {
            EventFidelity::ScreenOnly
        };
        Ok(FusedEventsReport {
            address: snap.address().to_string(),
            engine,
            session,
            fidelity,
            summary,
            process_tree,
            latest_key,
            cursor_reset,
            count: events.len(),
            truncated,
            events,
        })
    }

    fn capture_snapshot_meta_in(
        &self,
        procs: &ProcSnapshot,
        address: &str,
        visibility: DiscoveryScope,
        action_verb: &str,
    ) -> Result<(TuiSnapshot, TerminalOrigin, Option<u32>, bool, bool), GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        let info = self.call_rpc("terminal.get", &json!({ "terminal": address }), CALL_LIMIT)?;
        let origin = TerminalOrigin::from_labels(&parse_labels(&info["labels"]));
        if visibility == DiscoveryScope::SpawnManagedOnly
            && !matches!(origin, TerminalOrigin::SpawnManaged { .. })
        {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::ForbiddenExternal,
                format!(
                    "forbidden: read-only viewer cannot {action_verb} external terminal {address}"
                ),
            ));
        }
        let resolved_addr = info["address"].as_str().unwrap_or(address);
        let is_local = split_machine(resolved_addr).is_none();
        let cols = u16::try_from(info["cols"].as_u64().unwrap_or(0)).unwrap_or(0);
        let rows = u16::try_from(info["rows"].as_u64().unwrap_or(0)).unwrap_or(0);
        let live_state = parse_live_state(&info)?;
        let (is_live, pid) = match &live_state {
            TerminalLiveState::Live { pid } => (true, *pid),
            TerminalLiveState::Exited { .. } => (false, None),
        };
        // Never use a federated remote terminal's PID to inspect local `/proc` or sessions.
        let local_pid = is_local.then_some(pid).flatten();
        let osc_status = OscStatus::from_json(&info["status"]);
        let has_osc = osc_status.is_some();

        if is_live && let Some(raw_vt) = self.capture_styled_vt(resolved_addr, cols, rows)? {
            let snap = TuiSnapshot::from_styled_vt_observed(
                RawStyledSnapshot {
                    address: resolved_addr,
                    cols,
                    rows,
                    live_state,
                    title: info["title"].as_str(),
                    raw_vt: &raw_vt,
                },
                |plain_lines| {
                    let plain_text = plain_lines.join("\n");
                    let reading =
                        resolve_reading_in(procs, local_pid, &plain_text, osc_status.as_ref());
                    SnapshotObservation {
                        agent: reading.agent,
                        agent_status: reading.status,
                        rule: reading.rule,
                        blocker_visible: reading.blocker_visible,
                    }
                },
            );
            return Ok((snap, origin, local_pid, is_live, has_osc));
        }

        let read = self.call_rpc(
            "terminal.read",
            &json!({ "terminal": address, "lines": 0 }),
            CAPTURE_LIMIT,
        )?;
        let raw_text = read["text"].as_str().unwrap_or_default();
        let reading = resolve_reading_in(procs, local_pid, raw_text, osc_status.as_ref());
        let snap = TuiSnapshot::from_plain_text(RawPlainSnapshot {
            address: resolved_addr,
            cols,
            rows,
            live_state,
            how: read["how"].as_str().unwrap_or("screen"),
            complete: read["complete"].as_bool().unwrap_or(true),
            why: read["why"].as_str(),
            title: info["title"].as_str(),
            raw_text,
            agent: reading.agent.as_deref(),
            agent_status: reading.status,
            rule: reading.rule.as_deref(),
            blocker_visible: reading.blocker_visible,
        });
        Ok((snap, origin, local_pid, is_live, has_osc))
    }

    /// Executes a single [`TuiAction`] against a live terminal.
    ///
    /// When [`TuiAction::SendText`] (`SendPolicy::OnlyIf`) or [`TuiAction::SendKeys`]
    /// specifies `expected_guard: Some(want)`, performs an optimistic pre-flight
    /// verification by taking a fresh [`Self::snapshot`] right before issuing the write
    /// RPC (optimistic read-then-write verification across separate RPCs).
    /// Under `SnapshotFidelity::PlainTextOnly`, all guarded sends/keys fail closed with
    /// [`GlobalErrorKind::UnobservableSelection`]; guard mismatches return
    /// [`GlobalErrorKind::GuardMismatch`].
    pub fn execute(
        &self,
        address: &str,
        action: &TuiAction,
    ) -> Result<TuiActionOutcome, GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        match action {
            TuiAction::SendText {
                text,
                policy,
                wait_timeout_ms,
            } => {
                self.verify_optimistic_guard(address, policy.expected_guard())?;
                let (force, only_if) = policy.to_herdr_params();
                let mut params = serde_json::Map::new();
                params.insert("terminal".to_string(), json!(address));
                params.insert("text".to_string(), json!(text));
                params.insert("force".to_string(), json!(force));
                if let Some(cond) = only_if {
                    params.insert("if".to_string(), json!(cond));
                }
                let rpc_limit = match wait_timeout_ms {
                    Some(ms) => {
                        let dur = Duration::from_millis(*ms);
                        params.insert("wait".to_string(), json!(true));
                        params.insert("timeout".to_string(), json!(dur.as_secs_f64()));
                        dur.saturating_add(WAIT_BUFFER)
                    }
                    None => WRITE_LIMIT,
                };
                let result = self.call_rpc("terminal.send", &Value::Object(params), rpc_limit)?;
                Ok(TuiActionOutcome::TextSent {
                    status: result["status"].as_str().map(str::to_string),
                    turn: result["turn"].as_u64().unwrap_or(0),
                    started: result["started"].as_bool(),
                })
            }
            TuiAction::SendKeys {
                keys,
                expected_guard,
            } => {
                self.verify_optimistic_guard(address, *expected_guard)?;
                let specs: Vec<String> = keys
                    .as_slice()
                    .iter()
                    .map(KeyChord::to_herdr_spec)
                    .collect();
                let result = self.call_rpc(
                    "terminal.keys",
                    &json!({ "terminal": address, "keys": specs }),
                    CALL_LIMIT,
                )?;
                Ok(TuiActionOutcome::KeysSent {
                    status: result["status"].as_str().map(str::to_string),
                    turn: result["turn"].as_u64().unwrap_or(0),
                })
            }
            TuiAction::Interrupt { timeout_ms } => {
                let mut params = serde_json::Map::new();
                params.insert("terminal".to_string(), json!(address));
                let rpc_limit = match timeout_ms {
                    Some(ms) => {
                        let dur = Duration::from_millis(*ms);
                        params.insert("timeout".to_string(), json!(dur.as_secs_f64()));
                        dur.saturating_add(WAIT_BUFFER)
                    }
                    None => CALL_LIMIT.saturating_add(WAIT_BUFFER),
                };
                let result =
                    self.call_rpc("terminal.interrupt", &Value::Object(params), rpc_limit)?;
                Ok(TuiActionOutcome::Interrupted(InterruptReport {
                    outcome: InterruptOutcome::parse(
                        result["outcome"].as_str().unwrap_or_default(),
                    ),
                    key_sent: result["key"].as_str().map(str::to_string),
                }))
            }
            TuiAction::WaitSettled {
                after_turn,
                output_contains,
                timeout_ms,
            } => self
                .wait_settled_inner(
                    address,
                    *after_turn,
                    output_contains.as_deref(),
                    Duration::from_millis(*timeout_ms),
                )
                .map(TuiActionOutcome::Waited),
        }
    }

    /// Attaches or updates non-reserved observation metadata labels (`""` removes a key)
    /// without restarting or disrupting the terminal.
    ///
    /// Fails closed before issuing any RPC with [`GlobalErrorKind::InvalidParams`] if
    /// `labels` is empty, contains an invalid key, or attempts to write any
    /// Spawn-reserved key (`spawn_*`).
    pub fn tag_observe(
        &self,
        address: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, GlobalHerdrError> {
        TerminalAddress::parse(address)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::InvalidParams, msg))?;
        if labels.is_empty() {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::InvalidParams,
                "invalid_params: tag_observe requires at least one label",
            ));
        }
        for key in labels.keys() {
            if is_reserved_spawn_label(key) {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::InvalidParams,
                    format!(
                        "reserved_label: cannot mutate Spawn-managed label {key:?} via tag_observe"
                    ),
                ));
            }
            if key.is_empty() || key.contains('=') || key.chars().any(char::is_whitespace) {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::InvalidParams,
                    format!("invalid_label_key: {key:?}"),
                ));
            }
        }
        let result = self.call_rpc(
            "terminal.label",
            &json!({ "terminal": address, "labels": labels }),
            CALL_LIMIT,
        )?;
        Ok(parse_labels(&result["labels"]))
    }

    fn verify_optimistic_guard(
        &self,
        address: &str,
        expected_guard: Option<ScreenGuard>,
    ) -> Result<(), GlobalHerdrError> {
        let Some(want) = expected_guard else {
            return Ok(());
        };
        let actual = self.snapshot(address)?;
        if !actual.selection_observable() {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::UnobservableSelection,
                format!(
                    "unobservable_selection: terminal {address} guarded mutation rejected under PlainTextOnly fidelity"
                ),
            ));
        }
        let got = actual.guard();
        if got != want {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::GuardMismatch,
                format!(
                    "guard_mismatch: terminal {address} screen changed (expected {want}, got {got})"
                ),
            ));
        }
        Ok(())
    }

    /// Sends `keys` to `address` in a single `terminal.keys` RPC after verifying
    /// `expected_guard` against a fresh styled VT snapshot, returning typed [`KeySendError`].
    pub fn send_keys_guarded(
        &self,
        address: &str,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        TerminalAddress::parse(address)
            .map_err(|msg| TerminalError(format!("invalid terminal address {address}: {msg}")))?;
        if let Some(want) = expected_guard {
            let actual = self.snapshot(address).map_err(TerminalError::from)?;
            want.verify(address, Some(&actual))?;
        }
        let specs: Vec<String> = keys
            .as_slice()
            .iter()
            .map(KeyChord::to_herdr_spec)
            .collect();
        self.call_rpc(
            "terminal.keys",
            &json!({ "terminal": address, "keys": specs }),
            CALL_LIMIT,
        )
        .map_err(TerminalError::from)?;
        Ok(())
    }

    fn wait_settled_inner(
        &self,
        address: &str,
        after_turn: Option<u64>,
        output_contains: Option<&str>,
        timeout: Duration,
    ) -> Result<WaitOutcome, GlobalHerdrError> {
        if let Some(prev_turn) = after_turn
            && output_contains.is_none()
            && let Ok(info) =
                self.call_rpc("terminal.get", &json!({ "terminal": address }), CALL_LIMIT)
        {
            let cur_turn = info["turn"].as_u64().unwrap_or(0);
            let cur_status = info["status"]["state"].as_str().map(str::to_string);
            let resolved = info["address"].as_str().unwrap_or(address).to_string();
            match parse_live_state(&info)? {
                TerminalLiveState::Exited { cause } => {
                    return Ok(WaitOutcome {
                        terminal: resolved,
                        reason: WaitReason::Exit { cause },
                        status: cur_status,
                        turn: cur_turn,
                    });
                }
                TerminalLiveState::Live { .. }
                    if cur_turn > prev_turn && cur_status.as_deref() != Some("working") =>
                {
                    return Ok(WaitOutcome {
                        terminal: resolved,
                        reason: WaitReason::Status {},
                        status: cur_status,
                        turn: cur_turn,
                    });
                }
                TerminalLiveState::Live { .. } => {}
            }
        }
        let mut params = serde_json::Map::new();
        params.insert("terminal".to_string(), json!(address));
        params.insert("timeout".to_string(), json!(timeout.as_secs_f64()));
        if let Some(needle) = output_contains {
            params.insert("output".to_string(), json!(needle));
        }
        let result = self.call_rpc(
            "terminal.wait",
            &Value::Object(params),
            timeout.saturating_add(WAIT_BUFFER),
        )?;
        let exit_code = result["exit_code"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok());
        let signal = result["signal"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok());
        let from = result["from"].as_str().map(str::to_string);
        let wire_ended = result["ended"].as_bool().ok_or_else(|| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("terminal.wait missing boolean ended: {result}"),
            )
        })?;
        let raw_reason = result["reason"].as_str().unwrap_or("unknown");
        let reason = WaitReason::from_herdr(raw_reason, wire_ended, exit_code, signal, from)
            .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::Internal, msg))?;
        Ok(WaitOutcome {
            terminal: result["terminal"].as_str().unwrap_or(address).to_string(),
            reason,
            status: result["status"].as_str().map(str::to_string),
            turn: result["turn"].as_u64().unwrap_or(0),
        })
    }

    fn capture_styled_vt(
        &self,
        address: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Option<String>, GlobalHerdrError> {
        let deadline = Instant::now() + CAPTURE_LIMIT;
        let ctx = "herdr-core terminal.attach";
        let mut stream = connect_unix_deadline(&self.socket, deadline).map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                format!("{ctx} connect {}: {err}", self.socket.display()),
            )
        })?;

        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": { "generation": 1, "framed": true },
        })
        .to_string();
        write_all_deadline(
            &mut stream,
            format!("{hello_req}\n").as_bytes(),
            deadline,
            ctx,
        )?;

        let hello_line = read_line_unbuffered_deadline(&mut stream, deadline, ctx)?;
        if hello_line.is_empty() {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                "herdr-core hello closed socket without reply",
            ));
        }
        let hello_resp: Value = serde_json::from_str(&hello_line).map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!(
                    "herdr-core hello invalid JSON: {}",
                    bounded_attach_text(&err.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
                ),
            )
        })?;
        if hello_resp.get("error").is_some() || hello_resp["result"]["framed"] != true {
            return Ok(None);
        }

        let attach_req = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "terminal.attach",
            "params": {
                "terminal": address,
                "observe": true,
                "history": 0,
                "cols": cols,
                "rows": rows,
            }
        }))
        .map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("encode terminal.attach: {err}"),
            )
        })?;
        write_wire_frame_deadline(&mut stream, 0, WIRE_DATA, &attach_req, deadline, ctx)?;

        read_attach_first_paint(&mut stream, deadline)
    }

    fn call_rpc(
        &self,
        method: &str,
        params: &Value,
        limit: Duration,
    ) -> Result<Value, GlobalHerdrError> {
        self.call_rpc_raw(method, params, limit)
            .map_err(|err| err.into_error(method))
    }

    fn call_rpc_raw(
        &self,
        method: &str,
        params: &Value,
        limit: Duration,
    ) -> Result<Value, RpcFailure> {
        let deadline = Instant::now() + limit;
        let ctx = format!("herdr-core {method}");
        let mut stream = connect_unix_deadline(&self.socket, deadline).map_err(|err| {
            let unreachable = matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            );
            let global_err = GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                format!("{ctx} connect {}: {err}", self.socket.display()),
            );
            if unreachable {
                RpcFailure::ConnectUnreachable(global_err)
            } else {
                RpcFailure::Other(global_err)
            }
        })?;
        let mut line = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        })
        .to_string();
        line.push('\n');
        write_all_deadline(&mut stream, line.as_bytes(), deadline, &ctx)
            .map_err(RpcFailure::Other)?;
        let answer = read_rpc_line_deadline(&stream, deadline, &ctx).map_err(RpcFailure::Other)?;
        if answer.is_empty() {
            return Err(RpcFailure::Other(GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                format!("{ctx}: socket closed without reply"),
            )));
        }
        let parsed: Value = serde_json::from_str(&answer).map_err(|err| {
            RpcFailure::Other(GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("{ctx} invalid JSON: {err}"),
            ))
        })?;
        if let Some(error) = parsed.get("error") {
            return Err(RpcFailure::Refused {
                kind: error["data"]["kind"]
                    .as_str()
                    .unwrap_or("internal")
                    .to_string(),
                message: error["message"].as_str().unwrap_or_default().to_string(),
            });
        }
        Ok(parsed["result"].clone())
    }
}

/// One validated frame delivered on a [`HerdrAttachStream`]'s negotiated channel.
///
/// The handle owns exactly one `terminal.attach` channel; frames addressed to
/// other channels on the same connection are skipped by the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HerdrAttachFrame {
    /// Terminal output bytes (`WIRE_DATA`), each already bounded by the wire
    /// payload limit (the core chunks VT at 16 KiB).
    Data(Vec<u8>),
    /// The terminal's real grid size (`WIRE_RESIZE`, `u16le` columns then rows).
    Resize {
        /// Terminal columns.
        cols: u16,
        /// Terminal rows.
        rows: u16,
    },
    /// The channel ended (`WIRE_CLOSE`). The payload is the core's reason
    /// bytes (a short status for a finished program; empty when the close
    /// echoes this observer's own detach).
    Close(Vec<u8>),
}

/// A streaming, non-blocking `terminal.attach` handle for the web terminal
/// path (issue #452 PR 2A; native interactive upgrade).
///
/// In observe mode (`interactive == false`, the historical default) the
/// handshake requests `terminal.attach(observe: true)` and the handle only
/// receives output/resize/close frames; [`HerdrAttachStream::queue_input`]
/// and [`HerdrAttachStream::queue_resize`] are no-ops. In interactive mode
/// the handshake requests `observe: false` (the core applies the claimed
/// `cols`/`rows` to the PTY and makes this viewer the size leader) and the
/// caller may queue raw stdin (`WIRE_DATA`) and grid resizes (`WIRE_RESIZE`,
/// `u16le cols, rows`) on the negotiated channel — the exact `ttyd`-style
/// bidirectional contract of herdr-core at the pinned revision.
///
/// The handshake — framed `hello` JSON-RPC line, the `terminal.attach` request
/// as a channel-0 data frame, and its channel reply — runs synchronously with
/// deadlines exactly like [`HerdrGlobalClient::capture_styled_vt`]. The socket
/// is then switched to non-blocking mode: [`HerdrAttachStream::poll_frame`]
/// reassembles wire frames across `WouldBlock` reads, while outbound CREDIT,
/// CLOSE, INPUT and RESIZE frames are queued and flushed by the caller's poll
/// loop.
#[derive(Debug)]
pub struct HerdrAttachStream {
    stream: UnixStream,
    channel: u32,
    resize_notifications: bool,
    mode: HerdrAttachMode,
    /// Accumulated unparsed wire bytes (header + payload reassembly).
    inbound: Vec<u8>,
    /// Clean EOF observed after a zero-length read.
    eof: bool,
    /// Encoded outbound frames not yet fully written.
    outbound: Vec<u8>,
    /// Number of bytes of `outbound` already written.
    out_sent: usize,
    /// A CLOSE frame has been queued (or the Drop fallback ran); never send twice.
    close_state: HerdrCloseState,
}

/// Attachment direction negotiated with `herdr-core` on `terminal.attach`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HerdrAttachMode {
    /// Passive observe (`observe: true`): stdin/resize frames are ignored.
    Observe,
    /// Bidirectional interactive (`observe: false`): stdin/resize frames flow upstream.
    Interactive,
}

/// Outbound close-frame latch on a [`HerdrAttachStream`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HerdrCloseState {
    Open,
    CloseQueued,
}

impl HerdrAttachStream {
    /// Open the framed hello + passive `observe: true` attach handshake against `socket`.
    ///
    /// `cols`/`rows` are the observer's claimed size. With `observe: true` the
    /// core does not resize the PTY; when `resize_notifications` is accepted
    /// the core queues the terminal's real size as the first RESIZE frame
    /// (boundary 0, before the first paint).
    pub fn open(
        socket: &Path,
        address: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Self, GlobalHerdrError> {
        Self::open_with_mode(socket, address, cols, rows, false)
    }

    /// Open the attach handshake with an explicit mode.
    ///
    /// `interactive == false` delegates to the historical passive observe
    /// stream ([`Self::open`]); `interactive == true` requests
    /// `terminal.attach(observe: false)` so the core binds the PTY to the
    /// claimed `cols`/`rows` and accepts [`Self::queue_input`] /
    /// [`Self::queue_resize`] frames on the negotiated channel.
    pub fn open_with_mode(
        socket: &Path,
        address: &str,
        cols: u16,
        rows: u16,
        interactive: bool,
    ) -> Result<Self, GlobalHerdrError> {
        Self::open_with_limit_mode(socket, address, cols, rows, CALL_LIMIT, interactive)
    }

    /// Like [`Self::open`] but with an explicit total budget for the bounded
    /// non-blocking UDS connect and the deadline-driven handshake I/O.
    ///
    /// R12 F3: production callers use [`Self::open`] with [`CALL_LIMIT`];
    /// tests pass a short `limit` to deterministically exercise the
    /// full-accept-backlog timeout path without pinning a worker thread.
    pub fn open_with_limit(
        socket: &Path,
        address: &str,
        cols: u16,
        rows: u16,
        limit: Duration,
    ) -> Result<Self, GlobalHerdrError> {
        Self::open_with_limit_mode(socket, address, cols, rows, limit, false)
    }

    fn open_with_limit_mode(
        socket: &Path,
        address: &str,
        cols: u16,
        rows: u16,
        limit: Duration,
        interactive: bool,
    ) -> Result<Self, GlobalHerdrError> {
        let deadline = Instant::now() + limit;
        let ctx = "herdr-core terminal.attach stream";
        let mut stream = connect_unix_deadline(socket, deadline).map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                format!("{ctx} connect {}: {err}", socket.display()),
            )
        })?;

        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "hello",
            "params": { "generation": 1, "framed": true },
        })
        .to_string();
        write_all_deadline(
            &mut stream,
            format!("{hello_req}\n").as_bytes(),
            deadline,
            ctx,
        )?;

        let hello_line = read_line_unbuffered_deadline(&mut stream, deadline, ctx)?;
        if hello_line.is_empty() {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                "herdr-core hello closed socket without reply",
            ));
        }
        let hello_resp: Value = serde_json::from_str(&hello_line).map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!(
                    "herdr-core hello invalid JSON: {}",
                    bounded_attach_text(&err.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
                ),
            )
        })?;
        if hello_resp.get("error").is_some() || hello_resp["result"]["framed"] != true {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                "herdr-core refused the framed hello (result.framed != true)",
            ));
        }

        let attach_req = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "terminal.attach",
            "params": {
                "terminal": address,
                "observe": !interactive,
                "history": 0,
                "cols": cols,
                "rows": rows,
                // Interactive viewers own the grid and drive resizes themselves;
                // the core only pushes passive RESIZE notifications to observers.
                "resize_notifications": !interactive,
            }
        }))
        .map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("encode terminal.attach: {err}"),
            )
        })?;
        write_wire_frame_deadline(&mut stream, 0, WIRE_DATA, &attach_req, deadline, ctx)?;

        let (channel, resize_notifications) =
            read_attach_channel_reply(&mut stream, deadline, ctx)?;

        stream.set_nonblocking(true).map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("{ctx}: set nonblocking: {err}"),
            )
        })?;

        Ok(Self {
            stream,
            channel,
            resize_notifications,
            mode: if interactive {
                HerdrAttachMode::Interactive
            } else {
                HerdrAttachMode::Observe
            },
            inbound: Vec::new(),
            eof: false,
            outbound: Vec::new(),
            out_sent: 0,
            close_state: HerdrCloseState::Open,
        })
    }

    /// Whether this stream was opened in bidirectional interactive mode.
    #[must_use]
    pub fn is_interactive(&self) -> bool {
        self.mode == HerdrAttachMode::Interactive
    }

    /// Negotiated attach channel id.
    #[must_use]
    pub fn channel(&self) -> u32 {
        self.channel
    }

    /// Whether the core accepted RESIZE notifications for this channel.
    #[must_use]
    pub fn resize_notifications(&self) -> bool {
        self.resize_notifications
    }

    /// Whether a clean EOF has been observed on the socket.
    #[must_use]
    pub fn eof(&self) -> bool {
        self.eof
    }

    /// Queue a CREDIT frame granting `bytes` more bytes of terminal output.
    ///
    /// `bytes` must be the number of VT bytes consumed/forwarded since the
    /// previous credit (the browser's acknowledged count). The core starts
    /// the channel with a 256 KiB window, so credits track forwarded bytes
    /// exactly and the core's remaining credit never goes negative. Zero is
    /// a no-op.
    pub fn queue_credit(&mut self, bytes: u32) {
        if bytes == 0 {
            return;
        }
        self.queue_frame(WIRE_CREDIT, &bytes.to_le_bytes());
    }

    /// Queue a CLOSE frame detaching this observer. Idempotent.
    pub fn queue_close(&mut self) {
        if self.close_state == HerdrCloseState::CloseQueued {
            return;
        }
        self.close_state = HerdrCloseState::CloseQueued;
        self.queue_frame(WIRE_CLOSE, &[]);
    }

    /// Queue raw browser stdin bytes as a `WIRE_DATA` frame on the negotiated
    /// channel.
    ///
    /// This is the native interactive uplink (typed keys, paste, IME, control
    /// chords). It is a strict no-op unless the stream was opened with
    /// `interactive == true` via [`Self::open_with_mode`]: a passive observe
    /// attachment must never inject bytes into the PTY. The caller (the
    /// `spawn-cli` attach session) enforces the 64 KiB per-frame UTF-8 bound.
    pub fn queue_input(&mut self, data: &[u8]) {
        if self.mode != HerdrAttachMode::Interactive || data.is_empty() {
            return;
        }
        self.queue_frame(WIRE_DATA, data);
    }

    /// Queue a PTY grid resize as a `WIRE_RESIZE` frame carrying
    /// `cols: u16le, rows: u16le` on the negotiated channel.
    ///
    /// Like [`Self::queue_input`], this is a no-op on passive observe
    /// streams. In interactive mode herdr-core's `viewer_resize` makes this
    /// viewer the size leader and resizes the live PTY (and broadcasts the new
    /// size to any resize-notification observers).
    pub fn queue_resize(&mut self, cols: u16, rows: u16) {
        if self.mode != HerdrAttachMode::Interactive {
            return;
        }
        let mut payload = [0_u8; 4];
        payload[0..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..4].copy_from_slice(&rows.to_le_bytes());
        self.queue_frame(WIRE_RESIZE, &payload);
    }

    /// Whether encoded outbound frames are still waiting to be written.
    #[must_use]
    pub fn outbound_pending(&self) -> bool {
        self.out_sent < self.outbound.len()
    }

    /// Write as much of the queued outbound frames as the socket accepts.
    ///
    /// Returns `Ok(true)` when the queue is fully flushed and reset;
    /// `Ok(false)` when the socket would block and the remainder stays queued
    /// for the next poll. A hard I/O error is classified as a
    /// [`GlobalHerdrError`].
    pub fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        while self.out_sent < self.outbound.len() {
            match self.stream.write(&self.outbound[self.out_sent..]) {
                Ok(0) => {
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::Unavailable,
                        "herdr attach outbound write returned 0 bytes",
                    ));
                }
                Ok(n) => self.out_sent += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    // R7 P2-8: drop the already-written prefix so a queue that
                    // has accumulated many frames under slow consumption does
                    // not retain the whole history in `outbound`.
                    self.compact_outbound();
                    return Ok(false);
                }
                Err(err) => return Err(classify_io_error(&err, "herdr attach outbound write")),
            }
        }
        self.outbound.clear();
        self.out_sent = 0;
        Ok(true)
    }

    /// R7 P2-8: reclaim the written prefix of [`HerdrAttachStream::outbound`].
    ///
    /// - If nothing has been sent, there is nothing to reclaim.
    /// - If the whole buffer has been sent, reset both cursors.
    /// - Otherwise compact only when the cursor is past
    ///   [`OUTBOUND_COMPACT_THRESHOLD`] AND at least half the buffer is
    ///   already written (`out_sent * 2 >= outbound.len()`); the threshold
    ///   avoids a `drain` copy on every small partial write. After compaction
    ///   `out_sent` is zero and the unsent tail is the whole buffer.
    fn compact_outbound(&mut self) {
        if self.out_sent == 0 {
            return;
        }
        if self.out_sent >= self.outbound.len() {
            self.outbound.clear();
            self.out_sent = 0;
            return;
        }
        if self.out_sent >= OUTBOUND_COMPACT_THRESHOLD && self.out_sent * 2 >= self.outbound.len() {
            self.outbound.drain(..self.out_sent);
            self.out_sent = 0;
        }
    }

    /// Return the next complete frame addressed to this channel.
    ///
    /// Buffered bytes are decoded first; if no complete frame is available the
    /// method performs one non-blocking read (looping internally while data
    /// keeps arriving). Returns `Ok(None)` when no frame is available right
    /// now (`WouldBlock`, or EOF after buffered frames are drained).
    pub fn poll_frame(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        loop {
            if let Some(frame) = self.decode_buffered()? {
                return Ok(Some(frame));
            }
            if self.eof {
                return Ok(None);
            }
            let mut chunk = [0_u8; 16 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    self.eof = true;
                    if !self.inbound.is_empty() {
                        // A clean EOF may only follow a complete frame boundary.
                        // Bytes left in `inbound` are the head of a frame whose
                        // header/payload never arrived: surface a truncation
                        // error instead of silently dropping the tail.
                        return Err(GlobalHerdrError::new(
                            GlobalErrorKind::Internal,
                            format!(
                                "herdr attach stream ended with a truncated frame ({} buffered byte(s))",
                                self.inbound.len()
                            ),
                        ));
                    }
                    return Ok(None);
                }
                Ok(n) => {
                    self.inbound.extend_from_slice(&chunk[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) => return Err(classify_io_error(&err, "herdr attach read")),
            }
        }
    }

    fn queue_frame(&mut self, kind: u8, payload: &[u8]) {
        // R7 P2-8: reclaim a written prefix before appending so a long run of
        // small CREDIT frames against a slow peer cannot retain the full
        // history alongside the unsent tail.
        self.compact_outbound();
        // Callers queue only 4-byte CREDIT and empty CLOSE payloads.
        let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
        self.outbound.extend_from_slice(&self.channel.to_le_bytes());
        self.outbound.push(kind);
        self.outbound.extend_from_slice(&len.to_le_bytes());
        self.outbound.extend_from_slice(payload);
    }

    /// Decode one frame from the front of `inbound`, draining frames for other
    /// channels and returning the first frame addressed to this channel.
    fn decode_buffered(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        loop {
            if self.inbound.len() < WIRE_HEADER_LEN {
                return Ok(None);
            }
            let channel = u32::from_le_bytes([
                self.inbound[0],
                self.inbound[1],
                self.inbound[2],
                self.inbound[3],
            ]);
            let kind = self.inbound[4];
            let len = u32::from_le_bytes([
                self.inbound[5],
                self.inbound[6],
                self.inbound[7],
                self.inbound[8],
            ]) as usize;
            if len > MAX_WIRE_PAYLOAD {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::Internal,
                    format!("herdr attach frame payload {len} exceeds {MAX_WIRE_PAYLOAD}"),
                ));
            }
            let frame_len = WIRE_HEADER_LEN + len;
            if self.inbound.len() < frame_len {
                return Ok(None);
            }
            let payload = self.inbound[WIRE_HEADER_LEN..frame_len].to_vec();
            self.inbound.drain(..frame_len);

            if channel != self.channel {
                continue;
            }
            let frame = match kind {
                WIRE_DATA => HerdrAttachFrame::Data(payload),
                WIRE_RESIZE => {
                    if payload.len() != 4 {
                        return Err(GlobalHerdrError::new(
                            GlobalErrorKind::Internal,
                            format!(
                                "herdr attach RESIZE payload must be 4 bytes, got {}",
                                payload.len()
                            ),
                        ));
                    }
                    HerdrAttachFrame::Resize {
                        cols: u16::from_le_bytes([payload[0], payload[1]]),
                        rows: u16::from_le_bytes([payload[2], payload[3]]),
                    }
                }
                WIRE_CLOSE => HerdrAttachFrame::Close(payload),
                WIRE_CREDIT => {
                    return Err(GlobalHerdrError::new(
                        GlobalErrorKind::Internal,
                        "herdr-core sent CREDIT to an observer; credit flows viewer to core",
                    ));
                }
                // Unknown/future frame kinds are skipped rather than tearing
                // down a session against a newer core.
                _ => continue,
            };
            return Ok(Some(frame));
        }
    }
}

impl AsFd for HerdrAttachStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }
}

/// R7 P2-7: write every byte of `bytes` to `stream` before `deadline`,
/// advancing through the slice as writes accept bytes. The caller switches
/// the stream to blocking mode (the Drop impl does); each write gets a fresh
/// `SO_SNDTIMEO` equal to the remaining budget so a peer that never reads
/// cannot stall the dropping thread beyond [`DROP_CLOSE_TIMEOUT`].
///
/// Returns `true` only when the whole slice was written. Returns `false` at
/// zero remaining budget, a timeout/`WouldBlock`, `Ok(0)`, or any
/// non-`Interrupted` I/O error. `Interrupted` retries with a fresh deadline
/// check.
fn write_all_until(stream: &mut UnixStream, bytes: &[u8], deadline: Instant) -> bool {
    let mut written = 0usize;
    while written < bytes.len() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if remaining.is_zero() || stream.set_write_timeout(Some(remaining)).is_err() {
            return false;
        }
        match stream.write(&bytes[written..]) {
            Ok(0) => return false,
            Ok(n) => written += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}

impl Drop for HerdrAttachStream {
    fn drop(&mut self) {
        // R7 P2-7: detach at a clean wire-frame boundary with a BOUNDED
        // blocking flush. Any queued frame that was only partially written
        // (the socket was non-blocking and `flush` returned WouldBlock) is
        // completed first; the CLOSE frame is always queued AFTER the
        // preceding frames, so it can never be appended in the middle of a
        // CREDIT/DATA frame. If the tail write fails or exceeds the 200 ms
        // budget (the core closed the socket or stopped reading), skip the
        // standalone CLOSE: the fd close detaches the viewer regardless.
        // All errors are ignored.
        if !self.outbound_pending() && self.close_state == HerdrCloseState::CloseQueued {
            return;
        }
        let _ = self.stream.set_nonblocking(false);
        let deadline = Instant::now() + DROP_CLOSE_TIMEOUT;
        let tail_ok = write_all_until(&mut self.stream, &self.outbound[self.out_sent..], deadline);
        if tail_ok {
            self.outbound.clear();
            self.out_sent = 0;
        }
        if !tail_ok || self.close_state == HerdrCloseState::CloseQueued {
            return;
        }
        // No CLOSE was queued yet: emit the standalone 9-byte WIRE_CLOSE at
        // the current wire boundary, under the same deadline budget.
        self.close_state = HerdrCloseState::CloseQueued;
        let mut frame = [0_u8; WIRE_HEADER_LEN];
        frame[0..4].copy_from_slice(&self.channel.to_le_bytes());
        frame[4] = WIRE_CLOSE;
        frame[5..9].copy_from_slice(&0_u32.to_le_bytes());
        let _ = write_all_until(&mut self.stream, &frame, deadline);
    }
}

/// Read the `terminal.attach` JSON-RPC reply carried as a channel-0 DATA frame.
///
/// Returns `(channel, resize_notifications)`. A JSON-RPC error is mapped
/// through [`RpcFailure::into_error`] so callers classify `not_found`,
/// `finished`, `blocked` and the rest exactly like the one-shot client.
fn read_attach_channel_reply(
    stream: &mut UnixStream,
    deadline: Instant,
    ctx: &str,
) -> Result<(u32, bool), GlobalHerdrError> {
    loop {
        let Some((channel, kind, payload)) = read_wire_frame_deadline(stream, deadline)? else {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                format!("{ctx}: socket closed before attach reply"),
            ));
        };
        if channel != 0 || kind != WIRE_DATA {
            // The attach reply is the first channel-0 data frame; any earlier
            // unexpected frame is skipped until the reply or clean EOF.
            continue;
        }
        let reply: Value = serde_json::from_slice(&payload).map_err(|err| {
            GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!(
                    "{ctx} invalid JSON reply: {}",
                    bounded_attach_text(&err.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
                ),
            )
        })?;
        if let Some(error) = reply.get("error") {
            // R5 point 9 (QA R4 regression): pass the RAW protocol fields here
            // and let `RpcFailure::into_error` perform the single
            // redact→escape→bound pass. Pre-bounding with
            // `bounded_attach_text` ran redact twice: the second pass
            // re-matched the escaped `Authorization:` tail (the escaped C0
            // sequences are printable backslash runs with no ASCII whitespace)
            // and collapsed the preserved control suffix to one marker,
            // dropping `\nsecond\tline\u001b[31mRED`. This aligns this path
            // with the raw-field `call_rpc_raw` / `read_attach_first_paint`
            // paths.
            let refusal = RpcFailure::Refused {
                kind: error["data"]["kind"]
                    .as_str()
                    .unwrap_or("internal")
                    .to_owned(),
                message: error["message"].as_str().unwrap_or_default().to_owned(),
            };
            return Err(refusal.into_error("terminal.attach"));
        }
        let ch = reply["result"]["channel"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                GlobalHerdrError::new(
                    GlobalErrorKind::Internal,
                    format!(
                        "terminal.attach missing channel: {}",
                        bounded_attach_text(&reply.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
                    ),
                )
            })?;
        let resize_notifications = reply["result"]["resize_notifications"]
            .as_bool()
            .unwrap_or(false);
        return Ok((ch, resize_notifications));
    }
}

/// Create a `AF_UNIX` `SOCK_STREAM` socket that is non-blocking and
/// close-on-exec. The `SocketFlags::NONBLOCK | SocketFlags::CLOEXEC`
/// combination only exists on Linux/Android in the pinned rustix 1.1.6
/// (Apple targets omit those flags), so on every other Unix target the same
/// two properties are applied through `fcntl`/`ioctl`, mirroring
/// `spawn-cli/src/serve/transport.rs` `socket()`.
///
/// R14 M1: every UDS connect / backlog-fill / test-listener site in this
/// module routes through this helper so the portability split stays in one
/// place; the saturation error (`EAGAIN` on Linux/Android,
/// `ECONNREFUSED`/`EAGAIN` on Darwin/BSD) is then handled by the caller.
fn nonblocking_unix_socket() -> std::io::Result<rustix::fd::OwnedFd> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use rustix::net::{AddressFamily, SocketFlags, SocketType};
        rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        use rustix::net::{AddressFamily, SocketType};
        let fd = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)
            .map_err(std::io::Error::from)?;
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC).map_err(std::io::Error::from)?;
        rustix::io::ioctl_fionbio(&fd, true).map_err(std::io::Error::from)?;
        Ok(fd)
    }
}

/// R12 F3 / R14 M1: bounded non-blocking `AF_UNIX` connect with a hard
/// `deadline`, driving [`connect_unix_deadline_inner`] with a no-op EAGAIN
/// hook.
///
/// A blocking [`UnixStream::connect`] sleeps in the kernel when the peer's
/// accept backlog is saturated (Linux returns `EAGAIN` to a non-blocking
/// connect in that state; a blocking connect instead waits for an accept
/// slot), which can pin an HTTP worker thread well past the caller's deadline
/// on the `attach.rs::open_attach` path.
///
/// Platform saturation semantics (R14 M1, Codex R12 P1):
/// - Linux/Android: a full accept queue makes the non-blocking `connect`
///   fail with `EAGAIN` (an in-progress connect completes via
///   `poll(OUT)` + `SO_ERROR`); the loop backs off briefly and retries the
///   same socket until the deadline.
/// - Darwin/BSD (including macOS): XNU `uipc_connect` returns
///   `ECONNREFUSED` for BOTH a stale/unlistening socket and a full accept
///   queue (a full backlog never blocks a connect there). `CONNREFUSED` is
///   therefore returned IMMEDIATELY as
///   [`std::io::ErrorKind::ConnectionRefused`] and never retried: retrying
///   would break `RpcFailure::ConnectUnreachable` discovery and stall
///   stale-socket scans. `EAGAIN` is still retried on those targets if the
///   kernel ever reports it.
///
/// The raw `Errno` is converted with `std::io::Error::from`, which preserves
/// `NotFound` / `ConnectionRefused` kinds so `call_rpc_raw` can still
/// classify them as `RpcFailure::ConnectUnreachable`. On success the returned
/// stream is restored to blocking mode.
fn connect_unix_deadline(socket: &Path, deadline: Instant) -> std::io::Result<UnixStream> {
    connect_unix_deadline_inner(socket, deadline, &mut || {})
}

/// The retry loop behind [`connect_unix_deadline`]. `on_eagain` runs
/// immediately BEFORE every `EAGAIN` backoff sleep (R14 M5): the
/// deterministic delayed-accept tooth uses it as a scheduler-immune
/// rendezvous point with its acceptor thread. The hook is `FnMut` because
/// it fires once per retry.
fn connect_unix_deadline_inner<F>(
    socket: &Path,
    deadline: Instant,
    mut on_eagain: F,
) -> std::io::Result<UnixStream>
where
    F: FnMut(),
{
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::net::{SocketAddrUnix, connect, sockopt::socket_error};

    let addr = SocketAddrUnix::new(socket).map_err(std::io::Error::from)?;
    let fd = nonblocking_unix_socket()?;

    let timed_out = || {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "unix connect deadline elapsed before the socket connected",
        )
    };

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timed_out());
        }
        // R14 M1: the `CONNREFUSED` arm is deliberately kept separate from
        // the catch-all even though both currently return the preserved error:
        // it is the documented Darwin/BSD full-backlog/stale-socket
        // classification that must return IMMEDIATELY with no retry (see the
        // arm comment and the R14 portability audit). The named pattern is the
        // anchor for that contract and its teeth.
        #[allow(clippy::match_same_arms)]
        match connect(&fd, &addr) {
            Ok(()) => break,
            // EINTR: the match is the loop's last statement, so an empty arm
            // falls through to the next iteration with a fresh budget.
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::INPROGRESS) => {
                // Wait for the socket to become writable (connect completed or
                // failed), bounded by the remaining deadline; a signal
                // interrupting poll is retried with the fresh budget.
                let mut poll_remaining = remaining;
                loop {
                    if poll_remaining.is_zero() {
                        return Err(timed_out());
                    }
                    // Convert the remaining budget to a `Timespec`; the
                    // `Duration -> Timespec` conversion only fails when the
                    // second count exceeds `i64::MAX`, which a deadline-bounded
                    // wait cannot reach — clamp to the widest representable
                    // timeout rather than panicking.
                    let timeout = match Timespec::try_from(poll_remaining) {
                        Ok(timeout) => timeout,
                        Err(_) => Timespec {
                            tv_sec: i64::MAX,
                            tv_nsec: 999_999_999,
                        },
                    };
                    let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                    match poll(&mut fds, Some(&timeout)) {
                        Ok(0) => return Err(timed_out()),
                        Ok(_) => break,
                        Err(rustix::io::Errno::INTR) => {
                            // Refresh the budget; the inner loop repeats.
                            poll_remaining = deadline.saturating_duration_since(Instant::now());
                        }
                        Err(err) => return Err(std::io::Error::from(err)),
                    }
                }
                // Fetch the asynchronous connect result. Both error layers
                // are rustix `Errno` (the outer call result and SO_ERROR).
                match socket_error(&fd) {
                    Ok(Ok(())) => break,
                    Ok(Err(err)) | Err(err) => return Err(std::io::Error::from(err)),
                }
            }
            Err(rustix::io::Errno::AGAIN) => {
                // Full accept backlog (Linux/Android): invoke the rendezvous
                // hook BEFORE the backoff sleep so a test acceptor can align
                // its drain with the exact retry point (R14 M5).
                on_eagain();
                // Back off briefly and retry the same socket until the deadline.
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            // R14 M1: Darwin/BSD XNU reports a saturated accept queue (and a
            // stale/unlistening socket) as ECONNREFUSED. Return immediately
            // with the preserved `ConnectionRefused` kind — never retry — so
            // `RpcFailure::ConnectUnreachable` discovery stays exact and
            // stale-socket scans do not burn the deadline. On Linux/Android a
            // saturated queue reports EAGAIN in the arm above; this arm is
            // then only a genuine refused/unlistening socket.
            Err(err @ rustix::io::Errno::CONNREFUSED) => return Err(std::io::Error::from(err)),
            Err(err) => return Err(std::io::Error::from(err)),
        }
    }

    let stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

fn remaining_until(deadline: Instant, context: &str) -> Result<Duration, GlobalHerdrError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|dur| !dur.is_zero())
        .ok_or_else(|| {
            GlobalHerdrError::new(
                GlobalErrorKind::Unavailable,
                format!("{context}: total socket deadline exceeded"),
            )
        })
}

fn classify_io_error(err: &std::io::Error, context: &str) -> GlobalHerdrError {
    let kind = match err.kind() {
        std::io::ErrorKind::TimedOut
        | std::io::ErrorKind::WouldBlock
        | std::io::ErrorKind::NotFound
        | std::io::ErrorKind::ConnectionRefused => GlobalErrorKind::Unavailable,
        _ => GlobalErrorKind::Internal,
    };
    GlobalHerdrError::new(kind, format!("{context}: {err}"))
}

fn write_all_deadline(
    stream: &mut UnixStream,
    mut buf: &[u8],
    deadline: Instant,
    context: &str,
) -> Result<(), GlobalHerdrError> {
    while !buf.is_empty() {
        let rem = remaining_until(deadline, context)?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|err| classify_io_error(&err, context))?;
        match stream.write(buf) {
            Ok(0) => {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::Unavailable,
                    format!("{context}: socket write returned 0 bytes"),
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(classify_io_error(&err, context)),
        }
    }
    Ok(())
}

struct DeadlineReader<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl std::io::Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let rem = self
                .deadline
                .checked_duration_since(Instant::now())
                .filter(|dur| !dur.is_zero())
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "total socket deadline exceeded",
                    )
                })?;
            self.stream.set_read_timeout(Some(rem))?;
            match (&*self.stream).read(buf) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                other => return other,
            }
        }
    }
}

fn read_rpc_line_deadline(
    stream: &UnixStream,
    deadline: Instant,
    context: &str,
) -> Result<String, GlobalHerdrError> {
    let mut reader = std::io::BufReader::new(DeadlineReader { stream, deadline });
    let mut out = Vec::new();
    loop {
        let chunk = reader
            .fill_buf()
            .map_err(|err| classify_io_error(&err, context))?;
        if chunk.is_empty() {
            break;
        }
        let nl = chunk.iter().position(|&b| b == b'\n');
        let take = nl.map_or(chunk.len(), |idx| idx + 1);
        if out.len() + take > MAX_WIRE_PAYLOAD {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                format!("{context}: RPC response exceeded {MAX_WIRE_PAYLOAD} bytes"),
            ));
        }
        out.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if nl.is_some() {
            break;
        }
    }
    String::from_utf8(out).map_err(|err| {
        GlobalHerdrError::new(
            GlobalErrorKind::Internal,
            format!("{context}: non-UTF8 reply: {err}"),
        )
    })
}

fn read_attach_first_paint(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<Option<String>, GlobalHerdrError> {
    let ctx = "herdr-core terminal.attach";
    let mut target_channel: Option<u32> = None;
    let mut paint_bytes = Vec::new();
    while let Some((channel, kind, payload)) = read_wire_frame_deadline(stream, deadline)? {
        if channel == 0 && kind == WIRE_DATA {
            let reply: Value = serde_json::from_slice(&payload).map_err(|err| {
                GlobalHerdrError::new(
                    GlobalErrorKind::Internal,
                    format!("{ctx} invalid JSON: {err}"),
                )
            })?;
            if let Some(error) = reply.get("error") {
                let err_kind = error["data"]["kind"].as_str().unwrap_or("internal");
                if matches!(err_kind, "finished" | "not_found" | "needs_framed") {
                    return Ok(None);
                }
                let message = error["message"].as_str().unwrap_or_default();
                return Err(RpcFailure::Refused {
                    kind: err_kind.to_string(),
                    message: message.to_string(),
                }
                .into_error("terminal.attach"));
            }
            let ch = reply["result"]["channel"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| {
                    GlobalHerdrError::new(
                        GlobalErrorKind::Internal,
                        format!("terminal.attach missing channel: {reply}"),
                    )
                })?;
            target_channel = Some(ch);
            continue;
        }
        if target_channel == Some(channel) {
            if kind == WIRE_DATA {
                let take = payload
                    .len()
                    .min(MAX_PAINT_BYTES.saturating_sub(paint_bytes.len()));
                paint_bytes.extend_from_slice(&payload[..take]);
                let credit = u32::try_from(payload.len()).unwrap_or(u32::MAX);
                let _ = write_wire_frame_deadline(
                    stream,
                    channel,
                    WIRE_CREDIT,
                    &credit.to_le_bytes(),
                    deadline,
                    ctx,
                );
                if contains_bytes(&paint_bytes, b"\x1b[?9001h")
                    || contains_bytes(&paint_bytes, b"\x1b[?9001l")
                    || paint_bytes.len() >= MAX_PAINT_BYTES
                {
                    return Ok(Some(String::from_utf8_lossy(&paint_bytes).into_owned()));
                }
            } else if kind == WIRE_CLOSE {
                return Ok((!paint_bytes.is_empty())
                    .then(|| String::from_utf8_lossy(&paint_bytes).into_owned()));
            }
        }
    }
    Ok((!paint_bytes.is_empty()).then(|| String::from_utf8_lossy(&paint_bytes).into_owned()))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|win| win == needle)
}

fn read_line_unbuffered_deadline(
    stream: &mut UnixStream,
    deadline: Instant,
    context: &str,
) -> Result<String, GlobalHerdrError> {
    let mut buf = Vec::with_capacity(256);
    let mut peek = [0_u8; 4096];
    loop {
        let rem = remaining_until(deadline, context)?;
        stream
            .set_read_timeout(Some(rem))
            .map_err(|err| classify_io_error(&err, context))?;
        let peeked = match rustix::net::recv(&*stream, &mut peek[..], rustix::net::RecvFlags::PEEK)
        {
            Ok((0, _)) if buf.is_empty() => return Ok(String::new()),
            Ok((0, _)) => {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::Unavailable,
                    format!("{context}: unexpected EOF reading hello"),
                ));
            }
            Ok((n, _)) => n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(errno) => return Err(classify_io_error(&std::io::Error::from(errno), context)),
        };
        let slice = &peek[..peeked];
        let nl_pos = slice.iter().position(|&b| b == b'\n');
        let to_consume = nl_pos.map_or(peeked, |idx| idx + 1);
        let exceeds = if nl_pos.is_some() {
            buf.len() + to_consume > MAX_HELLO_LINE_BYTES
        } else {
            buf.len() + to_consume >= MAX_HELLO_LINE_BYTES
        };
        if exceeds {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::Internal,
                "herdr-core hello line exceeded limit",
            ));
        }
        let start = buf.len();
        buf.resize(start + to_consume, 0);
        DeadlineReader { stream, deadline }
            .read_exact(&mut buf[start..])
            .map_err(|err| classify_io_error(&err, context))?;
        if nl_pos.is_some() {
            break;
        }
    }
    String::from_utf8(buf).map_err(|err| {
        GlobalHerdrError::new(
            GlobalErrorKind::Internal,
            format!("{context}: hello line invalid UTF-8: {err}"),
        )
    })
}

fn write_wire_frame_deadline(
    stream: &mut UnixStream,
    channel: u32,
    kind: u8,
    payload: &[u8],
    deadline: Instant,
    context: &str,
) -> Result<(), GlobalHerdrError> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        GlobalHerdrError::new(
            GlobalErrorKind::InvalidParams,
            format!("{context}: frame too large"),
        )
    })?;
    let mut frame = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
    frame.extend_from_slice(&channel.to_le_bytes());
    frame.push(kind);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    write_all_deadline(stream, &frame, deadline, context)
}

fn read_exact_or_eof_start(
    reader: &mut DeadlineReader<'_>,
    buf: &mut [u8],
    context: &str,
) -> Result<bool, GlobalHerdrError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => {
                return Err(GlobalHerdrError::new(
                    GlobalErrorKind::Unavailable,
                    format!("{context}: unexpected EOF"),
                ));
            }
            Ok(n) => filled += n,
            Err(err) => return Err(classify_io_error(&err, context)),
        }
    }
    Ok(true)
}

fn read_wire_frame_deadline(
    stream: &UnixStream,
    deadline: Instant,
) -> Result<Option<(u32, u8, Vec<u8>)>, GlobalHerdrError> {
    let mut reader = DeadlineReader { stream, deadline };
    let mut header = [0_u8; WIRE_HEADER_LEN];
    if !read_exact_or_eof_start(&mut reader, &mut header, "herdr-core read framed header")? {
        return Ok(None);
    }
    let channel = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let kind = header[4];
    let len = u32::from_le_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_WIRE_PAYLOAD {
        return Err(GlobalHerdrError::new(
            GlobalErrorKind::Internal,
            format!("herdr-core framed payload {len} exceeds {MAX_WIRE_PAYLOAD}"),
        ));
    }
    let mut payload = vec![0_u8; len];
    if !read_exact_or_eof_start(&mut reader, &mut payload, "herdr-core read framed payload")?
        && !payload.is_empty()
    {
        return Err(GlobalHerdrError::new(
            GlobalErrorKind::Unavailable,
            "herdr-core read framed payload: unexpected EOF",
        ));
    }
    Ok(Some((channel, kind, payload)))
}

fn parse_live_state(item: &Value) -> Result<TerminalLiveState, GlobalHerdrError> {
    if item["state"].as_str() == Some("live") {
        let pid = item["pid"].as_u64().and_then(|v| u32::try_from(v).ok());
        return Ok(TerminalLiveState::Live { pid });
    }
    let code = item["exit_code"]
        .as_i64()
        .and_then(|v| i32::try_from(v).ok());
    let signal = item["signal"].as_i64().and_then(|v| i32::try_from(v).ok());
    let reason = item["reason"].as_str().map(str::to_string);
    let cause = ExitCause::from_herdr(code, signal, reason)
        .map_err(|msg| GlobalHerdrError::new(GlobalErrorKind::Internal, msg))?;
    Ok(TerminalLiveState::Exited { cause })
}

fn is_holder_socket(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let mut parts = stem.rsplit('.');
    match (parts.next(), parts.next()) {
        // `<session>.holder.sock`
        (Some(last), Some(prefix)) if !prefix.is_empty() && last.eq_ignore_ascii_case("holder") => {
            true
        }
        // `<session>.holder.<id>.sock`
        (Some(id), Some(prev)) => {
            !id.is_empty()
                && parts.next().is_some_and(|prefix| !prefix.is_empty())
                && prev.eq_ignore_ascii_case("holder")
        }
        _ => false,
    }
}

fn build_terminal_telemetry_in(
    procs: &ProcSnapshot,
    is_live: bool,
    is_local: bool,
    pid: Option<u32>,
    engine_hint: Option<&AgentEngine>,
) -> (
    Option<spawn_core::agent_events::SessionAttachment>,
    Option<TerminalTelemetrySummary>,
) {
    if !is_live {
        return (
            None,
            Some(TerminalTelemetrySummary {
                process_count: 0,
                child_count: 0,
                total_rss_kib: 0,
                active_command: None,
                discovery_status: SessionDiscoveryStatus::NoLivePid {},
                session_bytes: None,
                session_mtime_ms: None,
            }),
        );
    }
    if !is_local {
        return (
            None,
            Some(TerminalTelemetrySummary {
                process_count: 0,
                child_count: 0,
                total_rss_kib: 0,
                active_command: None,
                discovery_status: SessionDiscoveryStatus::RemoteTerminalUnscanned {},
                session_bytes: None,
                session_mtime_ms: None,
            }),
        );
    }
    let proc_tree = pid.and_then(|p| inspect_process_tree_in(procs, p));
    let outcome = pid.map(|p| discover_session_cached_in(procs, p, engine_hint, &[], true));
    let (session, discovery_status, session_bytes, session_mtime_ms) = match outcome {
        Some(o) => (o.attachment, o.status, o.file_bytes, o.file_mtime_ms),
        None => (None, SessionDiscoveryStatus::NoLivePid {}, None, None),
    };
    let telemetry = TerminalTelemetrySummary {
        process_count: proc_tree.as_ref().map_or(0, |t| t.process_count),
        child_count: proc_tree.as_ref().map_or(0, |t| t.child_count),
        total_rss_kib: proc_tree.as_ref().map_or(0, |t| t.total_rss_kib),
        active_command: proc_tree.and_then(|t| t.active_leaf_command),
        discovery_status,
        session_bytes,
        session_mtime_ms,
    };
    (session, Some(telemetry))
}

fn collect_session_events_in(
    procs: &ProcSnapshot,
    is_live: bool,
    is_local: bool,
    pid: Option<u32>,
    engine_hint: Option<&AgentEngine>,
    addr: &str,
) -> (
    Option<spawn_core::agent_events::SessionAttachment>,
    SessionDiscoveryStatus,
    Vec<FusedAgentEvent>,
) {
    if !is_local {
        return (
            None,
            SessionDiscoveryStatus::RemoteTerminalUnscanned {},
            Vec::new(),
        );
    }
    let Some(leader_pid) = pid.filter(|_| is_live) else {
        return (None, SessionDiscoveryStatus::NoLivePid {}, Vec::new());
    };
    let outcome = discover_session_cached_in(procs, leader_pid, engine_hint, &[], false);
    let Some(att) = outcome.attachment else {
        return (None, outcome.status, Vec::new());
    };
    match read_session_tail_lines(Path::new(&att.path), MAX_SESSION_READ_BYTES) {
        Ok(lines) => {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            let parsed = parse_session_lines(
                att.format,
                &refs,
                Some(addr),
                att.native_session_id.as_deref(),
            );
            (Some(att), outcome.status, parsed)
        }
        Err(err) => (
            Some(att),
            SessionDiscoveryStatus::ReadFailed {
                reason: spawn_core::agent_events::clean_summary(&err),
            },
            Vec::new(),
        ),
    }
}

/// Synthesizes screen-only [`FusedAgentEvent`] entries from a captured [`TuiSnapshot`].
pub fn herdr_events_from_snapshot(snap: &TuiSnapshot, is_live: bool) -> Vec<FusedAgentEvent> {
    let mut events = Vec::new();
    let digest = snap.guard().as_u64();
    let addr = Some(snap.address().to_string());
    let status_label = if is_live {
        match snap.agent_status() {
            AgentStatus::Idle => "idle",
            AgentStatus::Working => "working",
            AgentStatus::Blocked => "blocked",
            AgentStatus::Unknown => "unknown",
        }
    } else {
        "exited"
    };
    if snap.agent().is_some() || !is_live || snap.agent_status() != AgentStatus::Unknown {
        events.push(FusedAgentEvent {
            canonical_key: CanonicalEventKey::ScreenSignal {
                digest,
                rule: format!("state:{status_label}"),
            }
            .canonical_string(),
            timestamp_ms: None,
            fidelity: EventFidelity::ScreenOnly,
            origins: BTreeSet::from([EventOrigin::HerdrPty]),
            kind: FusedEventKind::ProcessState {
                status: status_label.to_string(),
                rule: snap.rule().map(str::to_string),
            },
            session_id: None,
            terminal_address: addr.clone(),
        });
    }
    if snap.agent_status() == AgentStatus::Blocked {
        let rule = snap.rule().unwrap_or("blocked").to_string();
        events.push(FusedAgentEvent {
            canonical_key: CanonicalEventKey::ScreenSignal {
                digest,
                rule: rule.clone(),
            }
            .canonical_string(),
            timestamp_ms: None,
            fidelity: EventFidelity::ScreenOnly,
            origins: BTreeSet::from([EventOrigin::HerdrPty]),
            kind: FusedEventKind::PromptBlocked {
                rule,
                choices_count: snap.choices().len(),
            },
            session_id: None,
            terminal_address: addr,
        });
    }
    events
}

fn osc_fallback_reading(osc: &OscStatus) -> AgentReading {
    let status = AgentStatus::from_herdr(&osc.state);
    AgentReading {
        agent: (!osc.app.is_empty()).then(|| osc.app.clone()),
        status,
        rule: osc.kind.clone(),
        blocker_visible: status == AgentStatus::Blocked,
        session: None,
        seq: 0,
        manifest: None,
    }
}

fn resolve_reading_in(
    procs: &ProcSnapshot,
    pid: Option<u32>,
    text: &str,
    osc_status: Option<&OscStatus>,
) -> AgentReading {
    let reading = observe_in(procs, pid, text, osc_status);
    if reading.agent.is_none()
        && let Some(osc) = osc_status
    {
        return osc_fallback_reading(osc);
    }
    reading
}

/// Derives a [`SnapshotObservation`] for a remote node terminal snapshot
/// without reading local `/proc`, reusing the exact screen/OSC rules as local
/// terminals and falling back to node-reported metadata when screen text alone
/// is inconclusive.
pub fn resolve_remote_snapshot_observation(
    plain_text: &str,
    osc_status: Option<&serde_json::Value>,
    fallback_agent: Option<&str>,
    fallback_status: AgentStatus,
) -> SnapshotObservation {
    let procs = ProcSnapshot::default();
    let osc = osc_status.and_then(OscStatus::from_json);
    let reading = resolve_reading_in(&procs, None, plain_text, osc.as_ref());
    let agent = reading
        .agent
        .or_else(|| fallback_agent.filter(|s| !s.is_empty()).map(str::to_string));
    let agent_status = if reading.status == AgentStatus::Unknown {
        fallback_status
    } else {
        reading.status
    };
    SnapshotObservation {
        agent,
        agent_status,
        rule: reading.rule,
        blocker_visible: reading.blocker_visible,
    }
}

fn split_machine(address: &str) -> Option<String> {
    address
        .split_once('/')
        .map(|(machine, _)| machine.to_string())
}

fn parse_labels(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use spawn_core::tui::{KeyChordSequence, SendPolicy, SnapshotFidelity};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(prefix: &str) -> TempDirGuard {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = Path::new("/tmp").join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("0700");
        TempDirGuard(dir)
    }

    #[test]
    fn discover_sockets_in_skips_holder_and_sorts() {
        let dir = temp_dir("shg-sock");
        std::fs::write(dir.0.join("b.sock"), b"").expect("b.sock");
        std::fs::write(dir.0.join("a.sock"), b"").expect("a.sock");
        std::fs::write(dir.0.join("a.holder.sock"), b"").expect("holder.sock");
        std::fs::write(dir.0.join("a.holder.75f572c8.sock"), b"").expect("holder.id.sock");
        std::fs::write(dir.0.join("notes.txt"), b"").expect("notes");

        let found = HerdrGlobalClient::discover_sockets_in(&dir.0).expect("discover");
        assert_eq!(found, vec![dir.0.join("a.sock"), dir.0.join("b.sock")]);
    }

    type MockLog = Arc<Mutex<Vec<(String, Value)>>>;

    fn mock_list_result() -> Value {
        json!({
            "terminals": [
                {
                    "address": "t1",
                    "name": "managed-1",
                    "labels": {
                        "spawn_owner": "loop-a",
                        "spawn_terminal": "spawn-exec_1"
                    },
                    "argv": ["claude"],
                    "cwd": "/repo",
                    "state": "live",
                    "pid": 111,
                    "cols": 200,
                    "rows": 50,
                    "title": "claude",
                    "turn": 2,
                    "keep": false
                },
                {
                    "address": "t2",
                    "name": null,
                    "labels": {},
                    "argv": ["python3", "menu.py"],
                    "cwd": "/tmp",
                    "state": "live",
                    "pid": 222,
                    "cols": 120,
                    "rows": 40,
                    "title": "menu",
                    "status": { "state": "blocked", "kind": "question" },
                    "turn": 0,
                    "keep": false
                },
                {
                    "address": "n252/t7",
                    "name": "remote-agy",
                    "labels": {},
                    "argv": ["agy"],
                    "cwd": "/work",
                    "state": "live",
                    "pid": 333,
                    "cols": 160,
                    "rows": 48,
                    "title": "agy",
                    "status": { "state": "working" },
                    "turn": 5,
                    "keep": true
                }
            ],
            "hidden_finished": 0,
            "machines": []
        })
    }

    fn mock_rpc_reply(method: &str, params: &Value) -> Value {
        match method {
            "hello" => json!({ "generation": 1, "framed": false }),
            "terminal.list" => mock_list_result(),
            "terminal.get" => {
                let term = params["terminal"].as_str().unwrap_or_default();
                let labels = if term == "t1" {
                    json!({
                        "spawn_owner": "loop-a",
                        "spawn_terminal": "spawn-exec_1"
                    })
                } else {
                    json!({})
                };
                json!({
                    "address": term,
                    "labels": labels,
                    "state": "live",
                    "pid": if term == "t1" { 101 } else { 222 },
                    "cols": 120,
                    "rows": 40,
                    "title": "menu",
                    "turn": 0
                })
            }
            "terminal.read" => {
                let text = match params["terminal"].as_str() {
                    Some("t_unnumbered") => "Choose backend:\n  Claude Code\n  OpenAI Codex\n",
                    Some("t_glyph") => "Menu:\n  ❯ 1. First option\n  2. Second option\n",
                    _ => "Menu:\n  1. First option\n  2. Second option\n",
                };
                json!({
                    "text": text,
                    "complete": true,
                    "how": "screen"
                })
            }
            "terminal.keys" => json!({ "status": "idle", "turn": 1 }),
            "terminal.send" => json!({ "status": "working", "turn": 1, "started": true }),
            "terminal.interrupt" => json!({ "outcome": "stopped", "key": "esc" }),
            "terminal.wait" => json!({
                "terminal": params["terminal"],
                "ended": true,
                "reason": "output",
                "status": "idle",
                "turn": 1
            }),
            "terminal.label" => {
                json!({ "address": params["terminal"], "labels": params["labels"] })
            }
            other => panic!("unexpected rpc {other}"),
        }
    }

    fn spawn_mock_rpc_server(sock: &Path) -> (std::thread::JoinHandle<()>, MockLog) {
        let listener = UnixListener::bind(sock).expect("bind mock socket");
        let recorded = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let recorded_srv = Arc::clone(&recorded);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    break;
                };
                let mut line = String::new();
                if std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .is_err()
                    || line.is_empty()
                {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).expect("valid rpc request");
                let method = req["method"].as_str().unwrap_or_default().to_string();
                let params = req["params"].clone();
                recorded_srv
                    .lock()
                    .expect("lock")
                    .push((method.clone(), params.clone()));
                if method == "__stop" {
                    let _ = (&stream).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
                    break;
                }
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": mock_rpc_reply(&method, &params),
                });
                (&stream)
                    .write_all(format!("{resp}\n").as_bytes())
                    .expect("write rpc response");
            }
        });
        (handle, recorded)
    }

    #[test]
    fn mock_rpc_covers_unfiltered_discovery_unobservable_guard_actions_and_reserved_labels() {
        let dir = temp_dir("shg-mock");
        let sock = dir.0.join("core.sock");
        let (srv, recorded) = spawn_mock_rpc_server(&sock);

        let client = HerdrGlobalClient::at_socket(&sock);
        let found = client.discover_all(false).expect("discover_all");
        assert_eq!(found.len(), 3);
        assert!(matches!(
            found[0].origin,
            TerminalOrigin::SpawnManaged { .. }
        ));
        assert_eq!(found[1].origin, TerminalOrigin::External {});
        assert_eq!(found[1].agent_status, AgentStatus::Blocked);
        assert_eq!(found[2].machine.as_deref(), Some("n252"));
        assert_eq!(found[2].agent_status, AgentStatus::Working);

        let plain_snap = client.snapshot("t2").expect("snapshot");
        assert_plain_text_blocks_guarded_mutations(&client, &plain_snap);

        let keys_outcome = client
            .execute(
                "t2",
                &TuiAction::SendKeys {
                    keys: KeyChordSequence::new(vec![
                        KeyChord::parse("down").expect("down"),
                        KeyChord::parse("enter").expect("enter"),
                    ])
                    .expect("non-empty keys"),
                    expected_guard: None,
                },
            )
            .expect("unguarded send_keys succeeds");
        assert!(matches!(
            keys_outcome,
            TuiActionOutcome::KeysSent { turn: 1, .. }
        ));

        let send_outcome = client
            .execute(
                "t2",
                &TuiAction::SendText {
                    text: "hello".to_string(),
                    policy: SendPolicy::OnlyIfIdle {},
                    wait_timeout_ms: Some(2000),
                },
            )
            .expect("send_text succeeds");
        assert!(matches!(
            send_outcome,
            TuiActionOutcome::TextSent {
                started: Some(true),
                ..
            }
        ));

        let int_outcome = client
            .execute(
                "t2",
                &TuiAction::Interrupt {
                    timeout_ms: Some(2000),
                },
            )
            .expect("interrupt");
        assert_eq!(
            int_outcome,
            TuiActionOutcome::Interrupted(InterruptReport {
                outcome: InterruptOutcome::Stopped {},
                key_sent: Some("esc".to_string()),
            })
        );

        assert_mock_wait_and_labels(&client, &sock, srv, &recorded);
    }

    fn assert_plain_text_blocks_guarded_mutations(
        client: &HerdrGlobalClient,
        plain_snap: &TuiSnapshot,
    ) {
        assert!(matches!(
            plain_snap.fidelity(),
            SnapshotFidelity::PlainTextOnly {
                complete: true,
                why: None,
                ..
            }
        ));
        assert!(!plain_snap.selection_observable());

        let enter_keys = KeyChordSequence::single(KeyChord::parse("enter").expect("enter"));
        let err = client
            .execute(
                "t2",
                &TuiAction::SendKeys {
                    keys: enter_keys,
                    expected_guard: Some(plain_snap.guard()),
                },
            )
            .expect_err("PlainTextOnly unmarked menu must fail closed on guarded keys");
        assert_eq!(err.kind, GlobalErrorKind::UnobservableSelection, "{err}");

        // Unnumbered menu (zero parsed choices) and glyph menu under PlainTextOnly MUST
        // equally fail closed on both guarded `SendKeys` and guarded `SendText` (`OnlyIf`).
        for addr in ["t_unnumbered", "t_glyph"] {
            let snap = client.snapshot(addr).expect("plain snapshot");
            assert!(!snap.selection_observable(), "{addr}");
            let keys_err = client
                .execute(
                    addr,
                    &TuiAction::SendKeys {
                        keys: KeyChordSequence::single(KeyChord::parse("enter").expect("enter")),
                        expected_guard: Some(snap.guard()),
                    },
                )
                .expect_err("PlainTextOnly guarded SendKeys must fail closed");
            assert_eq!(
                keys_err.kind,
                GlobalErrorKind::UnobservableSelection,
                "{addr}: {keys_err}"
            );
            let send_err = client
                .execute(
                    addr,
                    &TuiAction::SendText {
                        text: "confirm".to_string(),
                        policy: SendPolicy::OnlyIf {
                            expected_guard: snap.guard(),
                            status: None,
                        },
                        wait_timeout_ms: None,
                    },
                )
                .expect_err("PlainTextOnly guarded SendText must fail closed");
            assert_eq!(
                send_err.kind,
                GlobalErrorKind::UnobservableSelection,
                "{addr}: {send_err}"
            );
        }
    }

    fn assert_mock_wait_and_labels(
        client: &HerdrGlobalClient,
        _sock: &Path,
        srv: std::thread::JoinHandle<()>,
        recorded: &MockLog,
    ) {
        let wait_outcome = client
            .execute(
                "t2",
                &TuiAction::WaitSettled {
                    after_turn: None,
                    output_contains: Some("PICKED_2".to_string()),
                    timeout_ms: 2000,
                },
            )
            .expect("wait_settled");
        assert!(matches!(
            wait_outcome,
            TuiActionOutcome::Waited(ref w) if w.ended() && w.reason == WaitReason::Output {}
        ));

        for forbidden in [
            "spawn_owner",
            "spawn_terminal",
            "spawn_workspace",
            "spawn_custom",
            "SPAWN_OWNER",
        ] {
            let mut bad = BTreeMap::new();
            bad.insert(forbidden.to_string(), "evil".to_string());
            let err = client
                .tag_observe("t2", &bad)
                .expect_err("reserved label must fail closed before RPC");
            assert_eq!(
                err.kind,
                GlobalErrorKind::InvalidParams,
                "{forbidden}: {err}"
            );
            assert!(err.message.contains("reserved_label"), "{forbidden}: {err}");
        }

        let mut tags = BTreeMap::new();
        tags.insert("observed_by".to_string(), "test".to_string());
        let saved = client.tag_observe("t2", &tags).expect("tag_observe");
        assert_eq!(saved.get("observed_by").map(String::as_str), Some("test"));

        let _ = client.call_rpc("__stop", &json!({}), CALL_LIMIT);
        srv.join().expect("mock server thread");

        assert_recorded_mock_rpcs(recorded);
    }

    #[test]
    fn discover_all_fails_closed_on_missing_address_and_contradictory_exit() {
        for bad_list in [
            json!({ "terminals": [{ "state": "live", "labels": {} }] }),
            json!({
                "terminals": [{
                    "address": "t9",
                    "state": "finished",
                    "exit_code": 0,
                    "signal": 9,
                    "labels": {}
                }]
            }),
        ] {
            let dir = temp_dir("shg-bad");
            let sock = dir.0.join("bad.sock");
            let listener = UnixListener::bind(&sock).expect("bind");
            let payload = json!({ "jsonrpc": "2.0", "id": 1, "result": bad_list });
            let srv = std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut line = String::new();
                    let _ = std::io::BufReader::new(&stream).read_line(&mut line);
                    let _ = (&stream).write_all(format!("{payload}\n").as_bytes());
                }
            });
            let err = HerdrGlobalClient::at_socket(&sock)
                .discover_all(true)
                .expect_err("malformed terminal.list entry must fail closed");
            assert_eq!(err.kind, GlobalErrorKind::Internal, "{err}");
            assert!(
                err.message.contains("missing non-empty address")
                    || err.message.contains("contradictory Herdr exit state"),
                "{err}"
            );
            srv.join().expect("server");
        }
    }

    fn assert_recorded_mock_rpcs(recorded: &MockLog) {
        let calls = recorded.lock().expect("lock");
        let list_call = calls
            .iter()
            .find(|(m, _)| m == "terminal.list")
            .expect("terminal.list recorded");
        assert!(
            list_call.1.get("labels").is_none(),
            "global discovery must never filter by spawn_owner labels: {:?}",
            list_call.1
        );
        let read_calls: Vec<_> = calls.iter().filter(|(m, _)| m == "terminal.read").collect();
        assert!(!read_calls.is_empty(), "terminal.read must be recorded");
        for (_, params) in read_calls {
            assert_eq!(
                params["lines"],
                json!(0),
                "zero-invasion read must request lines=0: {params}"
            );
        }
        let keys_call = calls
            .iter()
            .find(|(m, _)| m == "terminal.keys")
            .expect("terminal.keys recorded");
        assert_eq!(keys_call.1["keys"], json!(["down", "enter"]));
        for (method, params) in calls.iter() {
            if method == "terminal.label" {
                let obj = params["labels"].as_object().expect("labels object");
                assert!(obj.keys().all(|k| !is_reserved_spawn_label(k)));
            }
        }
    }

    fn find_sibling_spawn_hc() -> Option<String> {
        let exe = std::env::current_exe().ok()?;
        for dir in [exe.parent(), exe.parent().and_then(Path::parent)]
            .into_iter()
            .flatten()
        {
            let candidate = dir.join("spawn-hc");
            if candidate.is_file() {
                return Some(candidate.display().to_string());
            }
        }
        None
    }

    fn require_spawn_hc_binary() -> String {
        if let Some(prog) = std::env::var_os("SPAWN_HERDR_CORE_PROGRAM")
            .map(|v| v.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
        {
            if prog.contains(std::path::MAIN_SEPARATOR) {
                assert!(
                    Path::new(&prog).is_file(),
                    "SPAWN_HERDR_CORE_PROGRAM={prog:?} does not exist"
                );
            }
            return prog;
        }
        if let Some(found) = find_sibling_spawn_hc() {
            return found;
        }

        let exe = std::env::current_exe().expect("current_exe");
        let profile_dir = exe.parent().and_then(Path::parent);
        let is_release = profile_dir
            .and_then(Path::file_name)
            .and_then(|s| s.to_str())
            == Some("release");
        let target_dir = profile_dir.and_then(Path::parent);
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("workspace root");

        let mut build = std::process::Command::new(env!("CARGO"));
        build
            .current_dir(&workspace_root)
            .args(["build", "--locked", "-p", "spawn-hc"]);
        if std::env::var("CARGO_NET_OFFLINE").is_ok_and(|v| v.eq_ignore_ascii_case("true")) {
            build.arg("--offline");
        }
        if is_release {
            build.arg("--release");
        }
        if let Some(dir) = target_dir {
            build.env("CARGO_TARGET_DIR", dir);
        }
        let output = build
            .output()
            .expect("invoke cargo build --locked -p spawn-hc");
        assert!(
            output.status.success(),
            "cargo build --locked -p spawn-hc failed:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        find_sibling_spawn_hc().unwrap_or_else(|| {
            panic!("spawn-hc binary still missing after cargo build in {workspace_root:?}")
        })
    }

    struct HcEnvGuard {
        root: PathBuf,
        socket: PathBuf,
        state_home: PathBuf,
        config_home: PathBuf,
        runtime_dir: PathBuf,
        program: String,
    }

    impl HcEnvGuard {
        fn new(program: String) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = Path::new("/tmp").join(format!("shg-real-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let state_home = root.join("st");
            let config_home = root.join("cfg");
            let runtime_dir = root.join("run");
            for d in [&root, &state_home, &config_home, &runtime_dir] {
                std::fs::create_dir_all(d).expect("mkdir");
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).expect("0700");
            }
            let socket = runtime_dir.join("hc.sock");
            Self {
                root,
                socket,
                state_home,
                config_home,
                runtime_dir,
                program,
            }
        }
    }

    impl Drop for HcEnvGuard {
        fn drop(&mut self) {
            let client = HerdrGlobalClient::at_socket(&self.socket);
            let _ = client.call_rpc("server.stop", &json!({}), Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(100));
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    // Reverse-video ONLY selection (`\x1b[7m...\x1b[0m`), zero text glyphs like `❯`.
    // Plain lines remain byte-for-byte identical whether item 1 or item 2 is selected.
    const REVERSE_VIDEO_MENU_SCRIPT: &str = r#"import sys, termios, tty, time
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
sel = 0
items = ["Allow action", "Deny action"]
def draw():
    sys.stdout.write("\x1b[2J\x1b[1;1HSelect action:\r\n")
    for idx, label in enumerate(items):
        if idx == sel:
            sys.stdout.write(f"  \x1b[7m{idx + 1}. {label}\x1b[0m\r\n")
        else:
            sys.stdout.write(f"  {idx + 1}. {label}\r\n")
    sys.stdout.flush()
try:
    tty.setraw(fd)
    draw()
    while True:
        ch = sys.stdin.read(1)
        if ch == "\x1b":
            seq = sys.stdin.read(2)
            if seq == "[B":
                sel = min(1, sel + 1)
                draw()
            elif seq == "[A":
                sel = max(0, sel - 1)
                draw()
        elif ch in ("\r", "\n"):
            time.sleep(0.15)
            sys.stdout.write(f"\r\nPICKED_{sel + 1}\r\n")
            sys.stdout.flush()
            break
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
time.sleep(30)
"#;

    fn launch_real_menu_terminal(env: &HcEnvGuard) -> String {
        let script_path = env.root.join("menu.py");
        std::fs::write(&script_path, REVERSE_VIDEO_MENU_SCRIPT).expect("write menu script");
        let mut cmd = std::process::Command::new(&env.program);
        for (name, _) in std::env::vars_os() {
            if name
                .to_str()
                .is_some_and(|n| n.starts_with("HERDR_") || n.starts_with("HC_"))
            {
                cmd.env_remove(name);
            }
        }
        let output = cmd
            .stdin(std::process::Stdio::null())
            .env("HC_SOCKET", &env.socket)
            .env("HC_SESSION", "ar1real")
            .env("XDG_STATE_HOME", &env.state_home)
            .env("XDG_CONFIG_HOME", &env.config_home)
            .env("XDG_RUNTIME_DIR", &env.runtime_dir)
            .args([
                "--json",
                "run",
                "--bg",
                "--",
                "python3",
                &script_path.to_string_lossy(),
            ])
            .output()
            .expect("launch external terminal via spawn-hc");
        assert!(
            output.status.success(),
            "spawn-hc run failed: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let run_json: Value =
            serde_json::from_slice(&output.stdout).expect("parse spawn-hc run --json output");
        run_json["address"]
            .as_str()
            .expect("terminal address")
            .to_string()
    }

    fn await_menu_snapshot(
        client: &HerdrGlobalClient,
        addr: &str,
        selected_idx: usize,
    ) -> TuiSnapshot {
        for _ in 0..40 {
            let cur = client.snapshot(addr).expect("snapshot");
            let choices = cur.choices();
            if choices.len() == 2
                && choices[selected_idx].selected
                && !choices[1 - selected_idx].selected
            {
                return cur;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("reverse-video menu choice {selected_idx} never highlighted");
    }

    fn verify_real_labels_and_interrupt(client: &HerdrGlobalClient, addr: &str) {
        let mut forbidden = BTreeMap::new();
        forbidden.insert("spawn_owner".to_string(), "spoofed".to_string());
        let label_err = client
            .tag_observe(addr, &forbidden)
            .expect_err("spawn_owner must be rejected fail-closed");
        assert_eq!(
            label_err.kind,
            GlobalErrorKind::InvalidParams,
            "{label_err}"
        );
        assert!(label_err.message.contains("reserved_label"), "{label_err}");

        let mut labels = BTreeMap::new();
        labels.insert("observed_by".to_string(), "ar1_r2".to_string());
        let saved = client.tag_observe(addr, &labels).expect("tag_observe");
        assert_eq!(saved.get("observed_by").map(String::as_str), Some("ar1_r2"));
        let after_tag = client.discover_all(false).expect("discover after tag");
        let still_external = after_tag
            .iter()
            .find(|t| t.address == addr)
            .expect("still present");
        assert_eq!(still_external.origin, TerminalOrigin::External {});

        let int_outcome = client
            .execute(
                addr,
                &TuiAction::Interrupt {
                    timeout_ms: Some(5000),
                },
            )
            .expect("interrupt");
        assert!(
            matches!(
                int_outcome,
                TuiActionOutcome::Interrupted(ref r)
                    if r.key_sent.is_some()
                        && matches!(
                            r.outcome,
                            InterruptOutcome::Exited {}
                                | InterruptOutcome::Stopped {}
                                | InterruptOutcome::Unreported {}
                        )
            ),
            "unexpected interrupt report: {int_outcome:?}"
        );
    }

    #[test]
    fn socket_scope_skips_stale_sockets_and_detects_ambiguous_addresses() {
        let dir = temp_dir("shg-scope");
        let stale_sock = dir.0.join("01-stale.sock");
        {
            let _dead = UnixListener::bind(&stale_sock).expect("bind stale socket");
        }
        let live_sock = dir.0.join("02-live.sock");
        let (srv1, _) = spawn_mock_rpc_server(&live_sock);
        let live_sock_2 = dir.0.join("03-live2.sock");
        let (srv2, _) = spawn_mock_rpc_server(&live_sock_2);

        let discovered = HerdrGlobalClient::discover_sockets_in(&dir.0).expect("discover sockets");
        assert_eq!(
            discovered,
            vec![stale_sock.clone(), live_sock.clone(), live_sock_2.clone()]
        );

        let single_scope = SocketScope::Discovered(vec![stale_sock.clone(), live_sock.clone()]);
        let items = HerdrGlobalClient::discover_in_scope(&single_scope, false, DiscoveryScope::All)
            .expect("skips stale ConnectionRefused socket");
        assert_eq!(items.len(), 3);

        let picked = HerdrGlobalClient::client_for_address(&single_scope, "t2")
            .expect("resolves unique live socket");
        assert_eq!(picked.socket(), live_sock.as_path());

        let bad_addr = HerdrGlobalClient::client_for_address(&single_scope, "../escape")
            .expect_err("traversal address must fail closed");
        assert_eq!(bad_addr.kind, GlobalErrorKind::InvalidParams, "{bad_addr}");

        let dup_scope =
            SocketScope::Discovered(vec![stale_sock, live_sock.clone(), live_sock_2.clone()]);
        let amb_err = HerdrGlobalClient::client_for_address(&dup_scope, "t2")
            .expect_err("duplicate terminal across sockets must fail closed");
        assert_eq!(amb_err.kind, GlobalErrorKind::AmbiguousAddress, "{amb_err}");

        let _ = HerdrGlobalClient::at_socket(&live_sock).call_rpc("__stop", &json!({}), CALL_LIMIT);
        let _ =
            HerdrGlobalClient::at_socket(&live_sock_2).call_rpc("__stop", &json!({}), CALL_LIMIT);
        srv1.join().expect("srv1");
        srv2.join().expect("srv2");
    }

    #[test]
    fn spawn_managed_only_scope_hides_and_forbids_external_terminals_without_reading_screens() {
        let dir = temp_dir("shg-managed-only");
        let sock = dir.0.join("core.sock");
        let (srv, recorded) = spawn_mock_rpc_server(&sock);
        let scope = SocketScope::Explicit(sock.clone());
        let client = HerdrGlobalClient::at_socket(&sock);

        let managed =
            HerdrGlobalClient::discover_in_scope(&scope, true, DiscoveryScope::SpawnManagedOnly)
                .expect("discover SpawnManagedOnly");
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].address, "t1");
        assert!(matches!(
            managed[0].origin,
            TerminalOrigin::SpawnManaged { .. }
        ));

        let managed_snap = client
            .snapshot_scoped("t1", DiscoveryScope::SpawnManagedOnly)
            .expect("snapshot SpawnManaged under SpawnManagedOnly");
        assert_eq!(managed_snap.address(), "t1");

        let ext_err = client
            .snapshot_scoped("t2", DiscoveryScope::SpawnManagedOnly)
            .expect_err("external terminal must be forbidden under SpawnManagedOnly");
        assert_eq!(
            ext_err.kind,
            GlobalErrorKind::ForbiddenExternal,
            "{ext_err}"
        );

        let _ = client.call_rpc("__stop", &json!({}), CALL_LIMIT);
        srv.join().expect("srv");

        let calls = recorded.lock().expect("lock");
        let read_targets: Vec<Option<&str>> = calls
            .iter()
            .filter(|(m, _)| m == "terminal.read")
            .map(|(_, p)| p["terminal"].as_str())
            .collect();
        assert_eq!(read_targets, vec![Some("t1"), Some("t1")]);
    }

    #[test]
    fn slow_drip_socket_hits_total_deadline_and_returns_unavailable() {
        let dir = temp_dir("shg-drip");
        let sock = dir.0.join("drip.sock");
        let listener = UnixListener::bind(&sock).expect("bind drip");
        let srv = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut line = String::new();
                let _ = std::io::BufReader::new(&stream).read_line(&mut line);
                for byte in b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n" {
                    if (&stream).write_all(&[*byte]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        });
        let started = Instant::now();
        let err = HerdrGlobalClient::at_socket(&sock)
            .call_rpc("terminal.list", &json!({}), Duration::from_millis(100))
            .expect_err("slow-drip response must exceed total 100ms deadline");
        assert_eq!(err.kind, GlobalErrorKind::Unavailable, "{err}");
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "elapsed {:?}",
            started.elapsed()
        );
        srv.join().expect("drip srv");
    }

    #[test]
    fn real_spawn_hc_global_styled_vt_guard_keys_reserved_labels_and_wait() {
        let program = require_spawn_hc_binary();
        let env = HcEnvGuard::new(program);
        let addr = launch_real_menu_terminal(&env);

        let sockets =
            HerdrGlobalClient::discover_sockets_in(&env.runtime_dir).expect("scan sockets");
        assert_eq!(sockets, vec![env.socket.clone()]);

        let client = HerdrGlobalClient::at_socket(&env.socket);
        let found = client.discover_all(false).expect("discover_all");
        let ext = found
            .iter()
            .find(|t| t.address == addr)
            .expect("unlabeled external terminal discovered");
        assert_eq!(ext.origin, TerminalOrigin::External {});
        assert!(matches!(
            ext.state,
            TerminalLiveState::Live { pid: Some(_) }
        ));

        let snap1 = await_menu_snapshot(&client, &addr, 0);
        assert!(matches!(
            snap1.fidelity(),
            SnapshotFidelity::StyledVt {
                cursor: Some(_),
                alt_screen: false,
                styled_lines,
            } if !styled_lines.is_empty()
        ));
        assert!(snap1.selection_observable());

        client
            .execute(
                &addr,
                &TuiAction::SendKeys {
                    keys: KeyChordSequence::single(KeyChord::parse("down").expect("down")),
                    expected_guard: Some(snap1.guard()),
                },
            )
            .expect("guarded down succeeds");

        let snap2 = await_menu_snapshot(&client, &addr, 1);
        assert_eq!(snap2.plain_lines(), snap1.plain_lines());
        assert_ne!(
            snap2.guard(),
            snap1.guard(),
            "reverse-video selection change 1 -> 2 must invalidate stale guard"
        );

        let stale_err = client
            .execute(
                &addr,
                &TuiAction::SendKeys {
                    keys: KeyChordSequence::single(KeyChord::parse("enter").expect("enter")),
                    expected_guard: Some(snap1.guard()),
                },
            )
            .expect_err("stale snap1 guard must reject enter");
        assert_eq!(
            stale_err.kind,
            GlobalErrorKind::GuardMismatch,
            "{stale_err}"
        );

        let watch_sock = env.socket.clone();
        let watch_addr = addr.clone();
        let watch_handle = std::thread::spawn(move || {
            HerdrGlobalClient::at_socket(&watch_sock).execute(
                &watch_addr,
                &TuiAction::WaitSettled {
                    after_turn: None,
                    output_contains: Some("PICKED_2".to_string()),
                    timeout_ms: 5000,
                },
            )
        });
        std::thread::sleep(Duration::from_millis(80));

        client
            .execute(
                &addr,
                &TuiAction::SendKeys {
                    keys: KeyChordSequence::single(KeyChord::parse("enter").expect("enter")),
                    expected_guard: Some(snap2.guard()),
                },
            )
            .expect("fresh snap2 guard allows enter");

        let wait_outcome = watch_handle
            .join()
            .expect("wait thread")
            .expect("wait_settled on PICKED_2");
        assert!(
            matches!(
                wait_outcome,
                TuiActionOutcome::Waited(ref w) if w.ended() && w.reason == WaitReason::Output {}
            ),
            "expected PICKED_2 wait output: {wait_outcome:?}"
        );

        verify_real_labels_and_interrupt(&client, &addr);
        eprintln!("REAL_SPAWN_HC_GLOBAL_VERIFIED address={addr} styled_vt=true");
    }

    #[cfg(target_os = "linux")]
    fn spawn_mock_events_uds(
        sock: &Path,
        child_pid: u32,
        external_reads: Arc<std::sync::atomic::AtomicUsize>,
        screen_text: Arc<std::sync::Mutex<String>>,
    ) -> std::thread::JoinHandle<()> {
        use std::io::Write as _;
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(sock).expect("bind mock");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut br = std::io::BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                if br.read_line(&mut line).is_err() || line.is_empty() {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).expect("json rpc");
                let method = req["method"].as_str().unwrap_or_default();
                if method == "__stop" {
                    let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                    break;
                }
                let reply = match method {
                    "terminal.list" => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "terminals": [
                                {
                                    "address": "t1",
                                    "labels": {"spawn_owner": "loop", "spawn_terminal": "spawn-exec_1"},
                                    "state": "live",
                                    "pid": child_pid,
                                    "cols": 80,
                                    "rows": 24,
                                    "title": "codex",
                                    "status": {"state": "working", "app": "codex"},
                                    "turn": 1
                                },
                                {
                                    "address": "t2",
                                    "labels": {},
                                    "state": "live",
                                    "pid": child_pid,
                                    "cols": 80,
                                    "rows": 24,
                                    "title": "ext",
                                    "turn": 1
                                }
                            ]
                        }
                    }),
                    "terminal.get" => {
                        let term = req["params"]["terminal"].as_str().unwrap_or_default();
                        let labels = if term == "t1" {
                            json!({"spawn_owner": "loop", "spawn_terminal": "spawn-exec_1"})
                        } else {
                            json!({})
                        };
                        json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "result": {
                                "address": term,
                                "labels": labels,
                                "state": "live",
                                "pid": child_pid,
                                "cols": 80,
                                "rows": 24,
                                "title": "codex",
                                "status": {"state": "working", "app": "codex"},
                                "turn": 1
                            }
                        })
                    }
                    "terminal.read" => {
                        if req["params"]["terminal"].as_str() == Some("t2") {
                            external_reads.fetch_add(1, Ordering::SeqCst);
                        }
                        let txt = screen_text
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "result": { "text": txt, "complete": true, "how": "screen" }
                        })
                    }
                    "hello" => json!({ "jsonrpc": "2.0", "id": req["id"], "result": {} }),
                    other => panic!("unexpected rpc {other}"),
                };
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let mut drain = [0_u8; 8];
                let _ = br.read(&mut drain);
            }
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn events_scoped_enforces_rbac_and_fuses_pty_with_discovered_session() {
        use std::io::Write as _;
        use std::sync::atomic::AtomicUsize;

        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let dir = temp_dir("events-fused");
        let sock = dir.0.join("hc.sock");
        let sess_path = dir.0.join("rollout-test.jsonl");
        let now_ms = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(1_800_000_000_000);
        {
            let mut f = std::fs::File::create(&sess_path).expect("create rollout");
            writeln!(
                f,
                r#"{{"ordinal":0,"timestamp":{},"type":"session_meta","payload":{{"session_id":"sess-hg-1","cwd":"{}"}}}}"#,
                now_ms - 2_000,
                dir.0.display()
            )
            .expect("write meta");
            writeln!(
                f,
                r#"{{"ordinal":1,"timestamp":{},"type":"response_item","payload":{{"type":"function_call","call_id":"call_hg_1","name":"Bash","arguments":{{"command":"ls"}}}}}}"#,
                now_ms - 1_000,
            )
            .expect("write call");
            writeln!(
                f,
                r#"{{"ordinal":2,"timestamp":{now_ms},"type":"response_item","payload":{{"type":"function_call_output","call_id":"call_hg_1","output":"ok"}}}}"#
            )
            .expect("write out");
            f.flush().expect("flush");
        }

        let mut child = ChildGuard(
            std::process::Command::new("python3")
                .args([
                    "-c",
                    "import sys,time; f=open(sys.argv[1],'r'); sys.stdout.write('READY\\n'); sys.stdout.flush(); time.sleep(30)",
                    sess_path.to_str().expect("utf8 path"),
                ])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("spawn fd holder"),
        );
        let child_pid = child.0.id();
        if let Some(ref mut out) = child.0.stdout {
            let mut br = std::io::BufReader::new(out);
            let mut line = String::new();
            let _ = br.read_line(&mut line);
        }

        let external_reads = Arc::new(AtomicUsize::new(0));
        let screen_text = Arc::new(std::sync::Mutex::new("Codex running\n".to_string()));
        let srv_handle = spawn_mock_events_uds(
            &sock,
            child_pid,
            Arc::clone(&external_reads),
            Arc::clone(&screen_text),
        );

        let client = HerdrGlobalClient::at_socket(&sock);
        assert_events_rbac_and_observability(
            &client,
            &sock,
            &external_reads,
            &sess_path,
            &screen_text,
            now_ms,
        );

        let _ = client.call_rpc("__stop", &json!({}), Duration::from_secs(2));
        srv_handle.join().expect("join mock srv");
    }

    #[cfg(target_os = "linux")]
    fn assert_events_rbac_and_observability(
        client: &HerdrGlobalClient,
        sock: &Path,
        external_reads: &std::sync::atomic::AtomicUsize,
        sess_path: &Path,
        screen_text: &std::sync::Mutex<String>,
        now_ms: i64,
    ) {
        use spawn_core::agent_events::AgentHealth;
        use std::io::Write as _;

        let scope = SocketScope::resolve(Some(sock), &HerdrDiscoveryEnv::default())
            .expect("resolve test socket scope");
        let viewer_list =
            HerdrGlobalClient::discover_in_scope(&scope, false, DiscoveryScope::SpawnManagedOnly)
                .expect("viewer list");
        assert_eq!(viewer_list.len(), 1);
        assert_eq!(viewer_list[0].address, "t1");
        assert_eq!(
            viewer_list[0]
                .session
                .as_ref()
                .and_then(|s| s.native_session_id.as_deref()),
            Some("sess-hg-1")
        );
        let tel = viewer_list[0]
            .telemetry
            .as_ref()
            .expect("terminal telemetry populated for live local terminal");
        assert!(tel.process_count >= 1);
        assert!(tel.session_bytes.unwrap_or(0) > 0);

        let err = client
            .events_scoped_since("t2", DiscoveryScope::SpawnManagedOnly, 50, None)
            .expect_err("viewer cannot read external events");
        assert_eq!(err.kind, GlobalErrorKind::ForbiddenExternal);
        assert_eq!(external_reads.load(Ordering::SeqCst), 0);

        let report = client
            .events_scoped_since("t1", DiscoveryScope::SpawnManagedOnly, 50, None)
            .expect("managed events");
        assert_eq!(report.fidelity, EventFidelity::SessionEnriched);
        assert_eq!(report.summary.health, AgentHealth::Busy {});
        assert_eq!(report.summary.tool_call_count, 1);
        assert!(
            report
                .process_tree
                .as_ref()
                .is_some_and(|t| t.process_count >= 1)
        );
        assert!(report.events.iter().any(|ev| {
            matches!(&ev.kind, FusedEventKind::ToolCompleted { tool_name, .. } if tool_name == "Bash")
        }));

        let cursor = report.latest_key.as_deref().expect("latest_key present");
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(sess_path)
            .expect("open rollout append");
        writeln!(
            f,
            r#"{{"ordinal":3,"timestamp":{},"type":"response_item","payload":{{"type":"function_call","call_id":"call_hg_2","name":"Read","arguments":{{"path":"lib.rs"}}}}}}"#,
            now_ms + 500
        )
        .expect("append call 2");
        f.flush().expect("flush append");

        // Unchanged screen + newly appended rollout event -> delivered cleanly.
        let delta = client
            .events_scoped_since("t1", DiscoveryScope::SpawnManagedOnly, 50, Some(cursor))
            .expect("incremental poll with new event");
        assert!(!delta.cursor_reset);
        assert_eq!(delta.events.len(), 1);
        assert!(matches!(
            &delta.events[0].kind,
            FusedEventKind::ToolStarted { tool_name, .. } if tool_name == "Read"
        ));

        // Screen spinner change with no new session records -> empty delta, no cursor_reset.
        *screen_text.lock().expect("lock screen") = "Codex running | spinner frame 2\n".to_string();
        let next_cursor = delta.latest_key.as_deref().expect("next latest_key");
        let spin_delta = client
            .events_scoped_since(
                "t1",
                DiscoveryScope::SpawnManagedOnly,
                50,
                Some(next_cursor),
            )
            .expect("spinner delta");
        assert!(!spin_delta.cursor_reset);
        assert!(spin_delta.events.is_empty());

        let reset = client
            .events_scoped_since(
                "t1",
                DiscoveryScope::SpawnManagedOnly,
                50,
                Some("nonexistent-cursor"),
            )
            .expect("unknown cursor resync");
        assert!(reset.cursor_reset);
        assert!(reset.events.len() > report.events.len());
    }

    #[test]
    fn federated_snapshot_and_events_never_inspect_local_pid() {
        let dir = temp_dir("shg-remote-pid");
        let sock = dir.0.join("remote-pid.sock");
        let self_pid = std::process::id();
        let listener = UnixListener::bind(&sock).expect("bind mock");
        let srv = std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut line = String::new();
                if std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .is_err()
                    || line.is_empty()
                {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).expect("valid rpc");
                let method = req["method"].as_str().unwrap_or_default();
                if method == "__stop" {
                    let _ = (&stream).write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
                    break;
                }
                let result = match method {
                    "hello" => json!({ "generation": 1, "framed": false }),
                    "terminal.get" => json!({
                        "address": req["params"]["terminal"],
                        "labels": {},
                        "state": "live",
                        "pid": self_pid,
                        "cols": 120,
                        "rows": 40,
                        "title": "remote"
                    }),
                    "terminal.read" => json!({
                        "text": "remote idle screen\n",
                        "complete": true,
                        "how": "screen"
                    }),
                    other => panic!("unexpected rpc {other}"),
                };
                let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                (&stream)
                    .write_all(format!("{resp}\n").as_bytes())
                    .expect("write rpc");
            }
        });

        let client = HerdrGlobalClient::at_socket(&sock);
        let procs = ProcSnapshot::capture();
        let (local_snap, _, local_pid, _, _) = client
            .capture_snapshot_meta_in(&procs, "t2", DiscoveryScope::All, "snapshot")
            .expect("local snapshot");
        assert_eq!(local_snap.address(), "t2");
        assert_eq!(local_pid, Some(self_pid));

        let (remote_snap, _, remote_local_pid, _, _) = client
            .capture_snapshot_meta_in(&procs, "n252/t7", DiscoveryScope::All, "snapshot")
            .expect("remote snapshot");
        assert_eq!(remote_snap.address(), "n252/t7");
        assert_eq!(
            remote_local_pid, None,
            "federated terminal must never resolve remote PID against local /proc"
        );
        let report = client
            .events_scoped_since("n252/t7", DiscoveryScope::All, 20, None)
            .expect("remote events");
        assert_eq!(report.process_tree, None);
        assert_eq!(
            report.summary.discovery_status,
            SessionDiscoveryStatus::RemoteTerminalUnscanned {}
        );

        let _ = client.call_rpc("__stop", &json!({}), CALL_LIMIT);
        let _ = srv.join();
    }

    fn attach_wire_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(WIRE_HEADER_LEN + payload.len());
        out.extend_from_slice(&channel.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn read_attach_test_frame(stream: &mut UnixStream) -> Option<(u32, u8, Vec<u8>)> {
        let mut header = [0_u8; WIRE_HEADER_LEN];
        let mut filled = 0;
        while filled < WIRE_HEADER_LEN {
            match stream.read(&mut header[filled..]) {
                Ok(0) => return None,
                Ok(n) => filled += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => panic!("read attach frame header: {err}"),
            }
        }
        let channel = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let kind = header[4];
        let len = u32::from_le_bytes(header[5..9].try_into().unwrap()) as usize;
        let mut payload = vec![0_u8; len];
        filled = 0;
        while filled < len {
            match stream.read(&mut payload[filled..]) {
                Ok(0) => panic!("short attach frame payload"),
                Ok(n) => filled += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => panic!("read attach frame payload: {err}"),
            }
        }
        Some((channel, kind, payload))
    }

    fn attach_stream_pair(channel: u32) -> (HerdrAttachStream, UnixStream) {
        attach_stream_pair_mode(channel, false)
    }

    fn attach_stream_pair_mode(channel: u32, interactive: bool) -> (HerdrAttachStream, UnixStream) {
        let (client_sock, peer) = UnixStream::pair().expect("unix pair");
        client_sock.set_nonblocking(true).expect("nonblocking");
        let stream = HerdrAttachStream {
            stream: client_sock,
            channel,
            resize_notifications: !interactive,
            mode: if interactive {
                HerdrAttachMode::Interactive
            } else {
                HerdrAttachMode::Observe
            },
            inbound: Vec::new(),
            eof: false,
            outbound: Vec::new(),
            out_sent: 0,
            close_state: HerdrCloseState::Open,
        };
        (stream, peer)
    }

    #[test]
    fn herdr_attach_stream_codec_reassembles_partial_frames_and_skips_channels() {
        let (mut att, mut peer) = attach_stream_pair(3);

        // Only the first four header bytes (the channel id) have arrived.
        peer.write_all(&[3_u8, 0, 0, 0])
            .expect("send partial header");
        assert_eq!(att.poll_frame().expect("poll partial"), None);

        // The rest of the RESIZE header plus its 4-byte payload arrive together.
        let resize = attach_wire_frame(3, WIRE_RESIZE, &[200_u8, 0, 50, 0]);
        peer.write_all(&resize[4..]).expect("send resize remainder");
        assert_eq!(
            att.poll_frame().expect("poll resize"),
            Some(HerdrAttachFrame::Resize {
                cols: 200,
                rows: 50
            })
        );

        // Our DATA frame followed by a foreign-channel frame in one write.
        let mut bundled = attach_wire_frame(3, WIRE_DATA, b"abc");
        bundled.extend(attach_wire_frame(9, WIRE_DATA, b"skip"));
        peer.write_all(&bundled).expect("send bundled frames");
        assert_eq!(
            att.poll_frame().expect("poll data"),
            Some(HerdrAttachFrame::Data(b"abc".to_vec()))
        );
        // The foreign frame is drained internally; with nothing else readable
        // the poll reports WouldBlock as None.
        assert_eq!(att.poll_frame().expect("poll foreign skip"), None);

        // A header declaring an over-limit payload fails closed.
        let mut bad_header = [0_u8; WIRE_HEADER_LEN];
        bad_header[0..4].copy_from_slice(&3_u32.to_le_bytes());
        bad_header[4] = WIRE_DATA;
        let over = u32::try_from(MAX_WIRE_PAYLOAD + 1).unwrap();
        bad_header[5..9].copy_from_slice(&over.to_le_bytes());
        peer.write_all(&bad_header).expect("send oversized header");
        let err = att.poll_frame().expect_err("oversized frame must error");
        assert_eq!(err.kind, GlobalErrorKind::Internal);
    }

    #[test]
    fn herdr_attach_stream_queues_credit_close_and_drop_frames() {
        let (mut att, mut peer) = attach_stream_pair(11);

        att.queue_credit(0);
        assert!(!att.outbound_pending());

        att.queue_credit(0x0102_0304);
        assert!(att.outbound_pending());
        assert!(att.flush_outbound().expect("flush credit"));
        assert!(!att.outbound_pending());
        let (ch, kind, payload) = read_attach_test_frame(&mut peer).expect("credit frame");
        assert_eq!(ch, 11);
        assert_eq!(kind, WIRE_CREDIT);
        assert_eq!(payload, 0x0102_0304_u32.to_le_bytes());

        att.queue_close();
        att.queue_close(); // idempotent
        assert!(att.flush_outbound().expect("flush close"));
        let (ch, kind, payload) = read_attach_test_frame(&mut peer).expect("close frame");
        assert_eq!(ch, 11);
        assert_eq!(kind, WIRE_CLOSE);
        assert!(payload.is_empty());

        // Dropping a handle that never queued CLOSE writes the best-effort frame.
        let (dropped, mut peer2) = attach_stream_pair(12);
        drop(dropped);
        let (ch, kind, payload) = read_attach_test_frame(&mut peer2).expect("drop close frame");
        assert_eq!(ch, 12);
        assert_eq!(kind, WIRE_CLOSE);
        assert!(payload.is_empty());
    }

    #[test]
    fn herdr_attach_stream_input_and_resize_only_flow_in_interactive_mode() {
        // Observe-mode handle: input/resize are strict no-ops (nothing is
        // encoded into the outbound queue); the first and only wire frame is
        // the explicit CLOSE below.
        let (mut observe, mut obs_peer) = attach_stream_pair(21);
        assert!(!observe.is_interactive());
        observe.queue_input(b"\x03ls\n");
        observe.queue_resize(132, 43);
        assert!(
            !observe.outbound_pending(),
            "observe queues no uplink frames"
        );
        assert!(observe.flush_outbound().expect("flush empty queue"));
        observe.queue_close();
        observe.flush_outbound().expect("flush observe close");
        let (ch, kind, payload) =
            read_attach_test_frame(&mut obs_peer).expect("observe close frame");
        assert_eq!((ch, kind), (21, WIRE_CLOSE));
        assert!(payload.is_empty());

        // Interactive handle: raw stdin and u16le resize frames are encoded on
        // the negotiated channel exactly as herdr-core expects.
        let (mut interactive, mut int_peer) = attach_stream_pair_mode(22, true);
        assert!(interactive.is_interactive());
        interactive.queue_input(b"\x03");
        interactive.queue_input(b"echo hi");
        interactive.queue_resize(120, 40);
        assert!(interactive.outbound_pending());
        assert!(
            interactive
                .flush_outbound()
                .expect("flush interactive uplink")
        );
        assert!(!interactive.outbound_pending());

        let (ch, kind, payload) = read_attach_test_frame(&mut int_peer).expect("ctrl-c data frame");
        assert_eq!(ch, 22);
        assert_eq!(kind, WIRE_DATA);
        assert_eq!(payload, b"\x03");
        let (ch, kind, payload) = read_attach_test_frame(&mut int_peer).expect("typed data frame");
        assert_eq!((ch, kind), (22, WIRE_DATA));
        assert_eq!(payload, b"echo hi");
        let (ch, kind, payload) = read_attach_test_frame(&mut int_peer).expect("resize frame");
        assert_eq!(ch, 22);
        assert_eq!(kind, WIRE_RESIZE);
        assert_eq!(
            payload,
            [120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat()
        );
    }

    #[test]
    fn herdr_attach_stream_open_interactive_handshake_requests_observe_false() {
        let dir = temp_dir("shg-attach-interactive");
        let sock = dir.0.join("attach-interactive.sock");
        let listener = UnixListener::bind(&sock).expect("bind mock interactive socket");
        let observed_uplink = Arc::new(Mutex::new(Vec::<(u8, Vec<u8>)>::new()));
        let uplink = Arc::clone(&observed_uplink);
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");

            let mut hello_line = Vec::new();
            let mut byte = [0_u8; 1];
            loop {
                conn.read_exact(&mut byte).expect("hello byte");
                if byte[0] == b'\n' {
                    break;
                }
                hello_line.push(byte[0]);
            }
            let hello: Value = serde_json::from_slice(&hello_line).expect("hello json");
            assert_eq!(hello["method"], "hello");
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
            )
            .expect("hello reply");

            let (ch, kind, payload) = read_attach_test_frame(&mut conn).expect("attach frame");
            assert_eq!((ch, kind), (0, WIRE_DATA));
            let req: Value = serde_json::from_slice(&payload).expect("attach json");
            assert_eq!(req["params"]["terminal"], "tmux-p0");
            assert_eq!(
                req["params"]["observe"], false,
                "interactive opens observe:false"
            );
            assert_eq!(req["params"]["resize_notifications"], false);
            assert_eq!(req["params"]["cols"], 132);
            assert_eq!(req["params"]["rows"], 43);

            let reply = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": { "channel": 7, "resize_notifications": false }
            })
            .to_string();
            conn.write_all(&attach_wire_frame(0, WIRE_DATA, reply.as_bytes()))
                .expect("attach reply");
            // Interactive core sends first paint directly (no boundary RESIZE).
            conn.write_all(&attach_wire_frame(7, WIRE_DATA, b"ready-prompt"))
                .expect("first paint");
            conn.flush().expect("flush");

            while let Some((ch, kind, payload)) = read_attach_test_frame(&mut conn) {
                if ch == 7 && matches!(kind, WIRE_DATA | WIRE_RESIZE) {
                    uplink.lock().expect("uplink lock").push((kind, payload));
                }
                if ch == 7 && kind == WIRE_CLOSE {
                    break;
                }
            }
        });

        let mut att = HerdrAttachStream::open_with_mode(&sock, "tmux-p0", 132, 43, true)
            .expect("open interactive attach");
        assert_eq!(att.channel(), 7);
        assert!(att.is_interactive());
        assert!(!att.resize_notifications());
        assert_eq!(
            att.poll_frame().expect("first paint"),
            Some(HerdrAttachFrame::Data(b"ready-prompt".to_vec()))
        );

        att.queue_input(b"\x03");
        att.queue_resize(120, 40);
        att.flush_outbound().expect("flush uplink");
        att.queue_close();
        att.flush_outbound().expect("flush close");
        drop(att);
        srv.join().expect("mock core thread");

        let uplink = observed_uplink.lock().expect("uplink lock").clone();
        assert!(
            uplink
                .iter()
                .any(|(kind, payload)| *kind == WIRE_DATA && payload == b"\x03"),
            "mock core must receive raw Ctrl-C stdin: {uplink:?}"
        );
        assert!(
            uplink.iter().any(|(kind, payload)| {
                *kind == WIRE_RESIZE
                    && payload == &[120_u16.to_le_bytes(), 40_u16.to_le_bytes()].concat()
            }),
            "mock core must receive the u16le resize: {uplink:?}"
        );
    }

    #[test]
    fn herdr_attach_stream_open_completes_handshake_and_streams_frames() {
        let dir = temp_dir("shg-attach-open");
        let sock = dir.0.join("attach.sock");
        let listener = UnixListener::bind(&sock).expect("bind mock attach socket");
        let observed_credit = Arc::new(Mutex::new(None::<u32>));
        let server_credit = Arc::clone(&observed_credit);
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");

            // Hello line.
            let mut hello_line = Vec::new();
            let mut byte = [0_u8; 1];
            loop {
                conn.read_exact(&mut byte).expect("hello byte");
                if byte[0] == b'\n' {
                    break;
                }
                hello_line.push(byte[0]);
            }
            let hello: Value = serde_json::from_slice(&hello_line).expect("hello json");
            assert_eq!(hello["method"], "hello");
            assert_eq!(hello["params"]["generation"], 1);
            assert_eq!(hello["params"]["framed"], true);
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
            )
            .expect("hello reply");

            // Attach request as a channel-0 DATA frame.
            let (ch, kind, payload) = read_attach_test_frame(&mut conn).expect("attach frame");
            assert_eq!(ch, 0);
            assert_eq!(kind, WIRE_DATA);
            let req: Value = serde_json::from_slice(&payload).expect("attach json");
            assert_eq!(req["method"], "terminal.attach");
            assert_eq!(req["params"]["terminal"], "t1");
            assert_eq!(req["params"]["observe"], true);
            assert_eq!(req["params"]["history"], 0);
            assert_eq!(req["params"]["resize_notifications"], true);

            let reply = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": { "channel": 7, "resize_notifications": true }
            })
            .to_string();
            conn.write_all(&attach_wire_frame(0, WIRE_DATA, reply.as_bytes()))
                .expect("attach reply");

            // Core ordering: real-size RESIZE at boundary 0, then paint DATA,
            // plus a frame on a channel this handle does not own.
            let size = [200_u16.to_le_bytes(), 50_u16.to_le_bytes()].concat();
            conn.write_all(&attach_wire_frame(7, WIRE_RESIZE, &size))
                .expect("resize");
            conn.write_all(&attach_wire_frame(7, WIRE_DATA, b"hello-vt"))
                .expect("data");
            conn.write_all(&attach_wire_frame(9, WIRE_DATA, b"foreign"))
                .expect("foreign");

            while let Some((ch, kind, payload)) = read_attach_test_frame(&mut conn) {
                if ch == 7 && kind == WIRE_CREDIT && payload.len() == 4 {
                    *server_credit.lock().expect("credit lock") =
                        Some(u32::from_le_bytes(payload.try_into().unwrap()));
                }
                if ch == 7 && kind == WIRE_CLOSE {
                    break;
                }
            }
        });

        let mut att = HerdrAttachStream::open(&sock, "t1", 120, 40).expect("open attach");
        assert_eq!(att.channel(), 7);
        assert!(att.resize_notifications());

        assert_eq!(
            att.poll_frame().expect("resize poll"),
            Some(HerdrAttachFrame::Resize {
                cols: 200,
                rows: 50
            })
        );
        assert_eq!(
            att.poll_frame().expect("data poll"),
            Some(HerdrAttachFrame::Data(b"hello-vt".to_vec()))
        );
        assert_eq!(att.poll_frame().expect("drain foreign"), None);

        att.queue_credit(9);
        assert!(att.flush_outbound().expect("credit flush"));
        att.queue_close();
        assert!(att.flush_outbound().expect("close flush"));
        drop(att);

        srv.join().expect("mock core thread");
        assert_eq!(*observed_credit.lock().expect("credit lock"), Some(9));
    }

    #[test]
    fn herdr_attach_stream_open_rejects_bad_hello_and_attach_error() {
        // A core that does not honor framed hello is an Unavailable failure.
        let dir = temp_dir("shg-attach-bad-hello");
        let sock = dir.0.join("bad-hello.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut byte = [0_u8; 1];
            loop {
                conn.read_exact(&mut byte).expect("hello byte");
                if byte[0] == b'\n' {
                    break;
                }
            }
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":false}}\n",
            )
            .expect("reply");
        });
        let err = HerdrAttachStream::open(&sock, "t1", 80, 24).expect_err("unframed hello");
        assert_eq!(err.kind, GlobalErrorKind::Unavailable);
        assert!(err.message.contains("framed hello"), "{}", err.message);
        srv.join().expect("server");

        // A terminal.attach JSON-RPC error classifies through RpcFailure.
        let dir = temp_dir("shg-attach-missing");
        let sock = dir.0.join("missing.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            let mut byte = [0_u8; 1];
            loop {
                conn.read_exact(&mut byte).expect("hello byte");
                if byte[0] == b'\n' {
                    break;
                }
            }
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
            )
            .expect("hello reply");
            let _ = read_attach_test_frame(&mut conn).expect("attach request");
            let error = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {
                    "code": -32_000,
                    "message": "terminal not found",
                    "data": { "kind": "not_found" }
                }
            })
            .to_string();
            conn.write_all(&attach_wire_frame(0, WIRE_DATA, error.as_bytes()))
                .expect("error reply");
        });
        let err = HerdrAttachStream::open(&sock, "gone", 80, 24).expect_err("attach error");
        assert_eq!(err.kind, GlobalErrorKind::NotFound, "{err}");
        srv.join().expect("server");
    }

    #[test]
    fn bounded_attach_text_truncates_on_char_boundary() {
        assert_eq!(bounded_attach_text("short", 256), "short");
        assert_eq!(bounded_attach_text("abcdef", 3), "abc...");
        // Exactly at the limit is not truncated.
        let exact = "x".repeat(10);
        assert_eq!(bounded_attach_text(&exact, 10), exact);
        // Multibyte text: truncation never splits a UTF-8 sequence.
        let text = "é".repeat(100);
        let bounded = bounded_attach_text(&text, 10);
        assert_eq!(bounded.chars().count(), 13); // 10 kept chars + "..."
        assert!(bounded.ends_with("..."));
        assert!(bounded[..bounded.len() - 3].chars().all(|c| c == 'é'));
    }

    #[test]
    fn bounded_attach_text_redacts_credentials_and_escapes_controls() {
        // A credential header value is redacted before bounding; the secret
        // material never reaches the bounded string and the marker is present.
        let secret = "dXNlcjpwYXNzLXNlY3JldA";
        let raw = format!("Authorization: Basic {secret}\nsecond line");
        let bounded = bounded_attach_text(&raw, 256);
        assert!(
            !bounded.contains(secret),
            "credential secret must be redacted: {bounded}"
        );
        assert!(
            bounded.contains("[redacted]"),
            "expected the redaction marker: {bounded}"
        );
        assert!(
            bounded.contains("Authorization: Basic"),
            "the scheme word stays while the value is redacted: {bounded}"
        );

        // The escaper turns raw line/control bytes into literal backslash
        // sequences and leaves no C0/DEL scalar in the output.
        let controls = "line1\nline2\r\n\ttab\x1b[31mred\x07\x7fend";
        let escaped = escape_single_line_controls(controls);
        assert!(
            escaped.contains("line1\\nline2\\r\\n\\ttab"),
            "newline/CR/tab escapes: {escaped:?}"
        );
        assert!(escaped.contains("\\u001b"), "ESC escape: {escaped:?}");
        assert!(escaped.contains("\\u0007"), "BEL escape: {escaped:?}");
        assert!(escaped.contains("\\u007f"), "DEL escape: {escaped:?}");
        assert!(
            !escaped.chars().any(|c| (c as u32) < 0x20 || c == '\u{7f}'),
            "escaped text has no raw control bytes: {escaped:?}"
        );
        // Printable Unicode passes through unchanged.
        assert_eq!(escape_single_line_controls("héllo → 终端"), "héllo → 终端");

        // End-to-end bounding also yields a single control-free line.
        let bounded_controls = bounded_attach_text(controls, 256);
        assert!(!bounded_controls.contains('\n'));
        assert!(!bounded_controls.contains('\r'));
        assert!(!bounded_controls.contains('\u{1b}'));
        assert!(bounded_controls.contains("\\n"));
        assert!(bounded_controls.contains("\\u001b"));
    }

    /// The exact decoded `error.message` from the Seed QA R4 refusal fixture:
    /// the wire JSON carries `\n` / `\t` / `\u001b` JSON escapes which serde
    /// decodes into real LF/TAB/ESC control bytes, and the message embeds
    /// a Bearer credential that must be redacted.
    const QA460_R3_ATTACH_REFUSAL_MESSAGE: &str = "attach failed Authorization: Bearer \
         qa460R3HOSTSECRET9fK2mX7\nsecond\tline\u{1b}[31mRED";

    fn assert_qa460_r3_refusal_contract(message: &str) {
        // Byte-exact pinned output of the single redact→escape→bound pass
        // over the QA fixture. The credential value is replaced by one
        // marker (the `Authorization: Bearer` scheme words stay), and the
        // decoded C0 controls are re-escaped to literal backslash sequences
        // with the ANSI tail intact. The R4 double-pass produced only
        // `…Authorization: Bearer [redacted]` (tail collapsed).
        const EXPECTED: &str = "herdr-core terminal.attach refused (busy): attach failed \
             Authorization: Bearer [redacted]\\nsecond\\tline\\u001b[31mRED";
        assert_eq!(message, EXPECTED, "exact single-sanitize refusal wire text");
        // The closed kind token classifies as StateConflict and the mapped
        // diagnostic keeps the method/kind prefix.
        assert!(
            message.starts_with("herdr-core terminal.attach refused (busy): "),
            "unexpected mapped prefix/message: {message:?}"
        );
        // The credential value never survives any sanitize pass.
        assert!(
            !message.contains("qa460R3HOSTSECRET9fK2mX7"),
            "raw credential leaked through the attach refusal mapping: {message:?}"
        );
        assert!(
            message.contains("[redacted]"),
            "redaction marker missing: {message:?}"
        );
        // No raw C0/DEL control byte may reach the forwarded diagnostic.
        assert!(!message.contains('\n'), "raw LF survived: {message:?}");
        assert!(!message.contains('\t'), "raw TAB survived: {message:?}");
        assert!(!message.contains('\u{1b}'), "raw ESC survived: {message:?}");
        // The control suffix must be preserved as literal backslash escapes
        // AFTER the single redact→escape→bound pass. This is the exact tail
        // the R4 double-sanitize regression collapsed: the second
        // `redact::headers` SchemeCarrying pass re-matched the escaped
        // `Authorization:` run (printable backslash sequences with no ASCII
        // whitespace) and folded `\nsecond\tline\u001b[31mRED` into the
        // marker.
        assert!(
            message.contains("\\nsecond\\tline\\u001b[31mRED"),
            "escaped control tail was dropped or re-collapsed: {message:?}"
        );
    }

    #[test]
    fn rpc_failure_refused_sanitizes_raw_fields_exactly_once() {
        // R5 point 9: `read_attach_channel_reply` passes the RAW kind and
        // message into `RpcFailure::Refused`; `into_error` owns the single
        // `bounded_attach_text` (redact → escape C0/DEL → char bound).
        // Calling `into_error` directly on the raw decoded payload pins the
        // single-pass contract and the preserved control tail.
        let err = RpcFailure::Refused {
            kind: "busy".to_owned(),
            message: QA460_R3_ATTACH_REFUSAL_MESSAGE.to_owned(),
        }
        .into_error("terminal.attach");
        assert_eq!(err.kind, GlobalErrorKind::StateConflict, "{err}");
        assert_qa460_r3_refusal_contract(&err.message);
    }

    #[test]
    fn attach_channel_rpc_error_frame_redacts_escapes_and_classifies() {
        // End-to-end replica of the Seed QA R4 tooth through the real framed
        // attach path: mock herdr core performs the framed hello handshake,
        // answers the attach request with a channel-0 DATA frame carrying
        // the exact QA JSON-RPC error (built via `serde_json`, so the real
        // controls are serialized as JSON `\n`/`\t`/`\u001b` escapes and
        // decoded back by `read_attach_channel_reply`), then
        // `HerdrAttachStream::open` returns the mapped `GlobalHerdrError`.
        // This fails against the R4 double-bounding wiring and passes with
        // the R5 raw-field / single-sanitize fix.
        let dir = temp_dir("shg-attach-rpc-error-r5");
        let sock = dir.0.join("rpc-error.sock");
        let listener = UnixListener::bind(&sock).expect("bind");
        let srv = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().expect("accept");
            // Consume the framed hello line (terminated by LF).
            let mut byte = [0_u8; 1];
            loop {
                conn.read_exact(&mut byte).expect("hello byte");
                if byte[0] == b'\n' {
                    break;
                }
            }
            conn.write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{\"generation\":1,\"framed\":true}}\n",
            )
            .expect("hello reply");
            let _ = read_attach_test_frame(&mut conn).expect("attach request frame");
            // serde_json emits the C0 controls as JSON string escapes,
            // byte-for-byte equivalent to the QA fixture literal.
            let error = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {
                    "code": -32_000,
                    "data": { "kind": "busy" },
                    "message": QA460_R3_ATTACH_REFUSAL_MESSAGE,
                }
            })
            .to_string();
            conn.write_all(&attach_wire_frame(0, WIRE_DATA, error.as_bytes()))
                .expect("rpc error frame");
            conn.flush().expect("flush error frame");
        });
        let err = HerdrAttachStream::open(&sock, "qa460host", 80, 24)
            .expect_err("JSON-RPC error must fail open");
        assert_eq!(err.kind, GlobalErrorKind::StateConflict, "{err}");
        assert_qa460_r3_refusal_contract(&err.message);
        srv.join().expect("mock herdr thread");
    }

    #[test]
    fn herdr_attach_stream_drop_skips_close_when_tail_write_fails() {
        let (mut att, peer) = attach_stream_pair(32);

        // Queue one CREDIT frame and simulate a flush that wrote only its
        // first 3 bytes before WouldBlock (those bytes are already in the
        // peer receive buffer; `out_sent` accounts for them).
        att.queue_credit(0x1122_3344);
        att.stream
            .write_all(&att.outbound[..3])
            .expect("write first 3 credit bytes");
        att.out_sent = 3;
        assert_eq!(att.close_state, HerdrCloseState::Open);

        // The core end vanishes: the bounded tail write fails with
        // BrokenPipe. The extracted helper reports failure and must not arm
        // close_queued (the standalone CLOSE is skipped on a dead socket).
        // R7 P2-7: the old `write_outbound_tail_blocking` method is replaced
        // by the deadline-bounded free helper the Drop impl now uses.
        // R17-1 (Codex High CR R15, Darwin/XNU teardown determinism): a
        // sibling `fork()..exec()` test can transiently retain a duplicate of
        // `peer` before O_CLOEXEC closes it on exec. On Darwin/XNU,
        // `peer.shutdown(Shutdown::Both)` then leaves `att.stream` writable:
        // XNU discards bytes sent to a shut-down receive buffer while
        // reporting `Ok`, so the tail `write_all_until` could still succeed
        // and the BrokenPipe arm would flake on macOS. Shutting down
        // `att.stream`'s OWN write side forces a deterministic EPIPE on both
        // Linux and macOS regardless of transient `peer` dups.
        att.stream
            .shutdown(std::net::Shutdown::Write)
            .expect("shutdown attach stream write side");
        drop(peer);
        let tail_deadline = Instant::now() + DROP_CLOSE_TIMEOUT;
        assert!(
            !write_all_until(
                &mut att.stream,
                &att.outbound[att.out_sent..],
                tail_deadline
            ),
            "tail write to a closed peer must fail"
        );
        assert_eq!(
            att.close_state,
            HerdrCloseState::Open,
            "CLOSE must not be queued after tail failure"
        );
        assert!(
            att.out_sent < att.outbound.len(),
            "tail remains for drop fallback"
        );

        // Dropping the stream runs the same guarded path and must not panic.
        drop(att);
    }

    /// R7 P2-7: the Drop-time tail/close flush is bounded by
    /// [`DROP_CLOSE_TIMEOUT`]. A peer that never reads keeps the kernel send
    /// buffer full; even with a 10 s send timeout configured on the socket,
    /// `drop` must return well under 600 ms (the helper overrides the timeout
    /// with the 200 ms remaining budget before each write).
    #[test]
    fn r7_herdr_attach_stream_drop_bounds_blocking_flush_to_timeout() {
        let (mut att, _peer) = attach_stream_pair(32);
        att.stream
            .set_nonblocking(true)
            .expect("fixture socket starts nonblocking");

        // Fill the kernel send buffer with direct writes until WouldBlock;
        // the peer (`_peer`) is never read and stays alive until test end.
        let fill_bytes = vec![0xAB_u8; 1 << 20];
        let mut accepted_bytes = 0usize;
        loop {
            match att.stream.write(&fill_bytes) {
                Ok(n) => accepted_bytes += n,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("filling the send buffer must succeed until full: {err}"),
            }
            assert!(accepted_bytes < 16 << 20, "send buffer never filled");
        }
        assert!(accepted_bytes > 0, "at least one filler byte was accepted");

        // A large unsent userspace tail awaits the Drop flush.
        att.outbound = vec![0xCD_u8; 8 << 20];
        att.out_sent = 0;
        att.close_state = HerdrCloseState::Open;
        // The test's own long timeout must be overridden by the Drop budget.
        att.stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .expect("set a long write timeout");

        let started = Instant::now();
        drop(att);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "Drop blocking flush was not bounded: elapsed={elapsed:?}"
        );
    }

    /// R7 P2-7: the deadline helper's pure control flow: empty slices are
    /// trivially complete; an already-expired deadline fails; a dead peer
    /// fails fast with a non-Interrupted error.
    #[test]
    fn r7_write_all_until_deadline_control_flow() {
        let (mut att, peer) = attach_stream_pair(33);
        assert!(write_all_until(
            &mut att.stream,
            &[],
            Instant::now() + Duration::from_secs(1)
        ));
        assert!(!write_all_until(
            &mut att.stream,
            b"not-empty",
            Instant::now()
                .checked_sub(Duration::from_millis(1))
                .expect("the monotonic clock is at least 1 ms past its epoch")
        ));
        drop(peer);
        let payload = vec![0xEF_u8; 64 * 1024];
        assert!(
            !write_all_until(
                &mut att.stream,
                &payload,
                Instant::now() + DROP_CLOSE_TIMEOUT
            ),
            "write to a closed peer must report failure"
        );
    }

    /// R7 P2-8: the compaction predicate table.
    #[test]
    fn r7_compact_outbound_table_reclaims_written_prefix() {
        // (buffer len, out_sent, expected len after compact, expected sent)
        let cases: &[(usize, usize, usize, usize)] = &[
            (0, 0, 0, 0),
            (100, 0, 100, 0),             // nothing written
            (100, 100, 0, 0),             // whole buffer sent -> reset
            (4095, 4095, 0, 0),           // cursor at end -> reset
            (10_000, 4000, 10_000, 4000), // below threshold
            (10_000, 4096, 10_000, 4096), // threshold met but < half
            (8192, 4096, 4096, 0),        // exactly half + threshold
            (10_000, 5000, 5000, 0),      // at least half -> drain prefix
            (20_000, 12_000, 8000, 0),    // majority written -> drain
        ];
        for &(len, sent, exp_len, exp_sent) in cases {
            let (mut att, _peer) = attach_stream_pair(1);
            att.outbound = vec![0_u8; len];
            att.out_sent = sent;
            att.compact_outbound();
            assert_eq!(att.outbound.len(), exp_len, "len for ({len},{sent})");
            assert_eq!(att.out_sent, exp_sent, "sent for ({len},{sent})");
        }

        // Compaction preserves exactly the unsent suffix byte-for-byte.
        let (mut att, _peer) = attach_stream_pair(2);
        att.outbound = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let original = att.outbound.clone();
        att.out_sent = 5000;
        att.compact_outbound();
        assert_eq!(att.outbound, original[5000..]);
        assert_eq!(att.out_sent, 0);
    }

    /// R7 P2-8: `queue_frame` compacts a qualifying written prefix BEFORE
    /// appending the new frame, preserving wire order.
    #[test]
    fn r7_queue_frame_compacts_before_append() {
        let (mut att, _peer) = attach_stream_pair(7);
        att.outbound = vec![0xAA_u8; 10_000];
        att.out_sent = 5000;
        att.queue_credit(0x0102_0304);

        assert_eq!(att.out_sent, 0);
        assert_eq!(att.outbound.len(), 5000 + WIRE_HEADER_LEN + 4);
        assert!(
            att.outbound[..5000].iter().all(|&byte| byte == 0xAA),
            "the unsent prefix tail is retained"
        );
        let frame = &att.outbound[5000..];
        assert_eq!(frame[0..4], 7_u32.to_le_bytes());
        assert_eq!(frame[4], WIRE_CREDIT);
        assert_eq!(frame[5..9], 4_u32.to_le_bytes());
        assert_eq!(frame[9..13], 0x0102_0304_u32.to_le_bytes());
    }

    /// R7 P2-8: the real `flush_outbound` WouldBlock arm compacts a
    /// qualifying queue against a genuinely full kernel send buffer.
    #[test]
    fn r7_flush_outbound_wouldblock_compacts_qualifying_state() {
        let (mut att, _peer) = attach_stream_pair(9);
        att.stream.set_nonblocking(true).expect("nonblocking");

        // Fill the kernel send buffer with direct writes.
        let fill_bytes = vec![0x55_u8; 1 << 20];
        let mut accepted_bytes = 0usize;
        loop {
            match att.stream.write(&fill_bytes) {
                Ok(n) => accepted_bytes += n,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("fill: {err}"),
            }
            assert!(accepted_bytes < 16 << 20);
        }

        // A qualifying partial-write state: 5000 of 10000 queued bytes were
        // accepted (cursor simulated exactly as a successful write advances
        // it); the next flush hits the full buffer immediately.
        att.outbound = vec![0x77_u8; 10_000];
        att.out_sent = 5000;
        let flushed = att
            .flush_outbound()
            .expect("WouldBlock is Ok(false), not an error");
        assert!(!flushed);
        assert_eq!(att.out_sent, 0, "WouldBlock arm compacts the prefix");
        assert_eq!(att.outbound.len(), 5000, "only the unsent tail remains");
        assert!(att.outbound.iter().all(|&byte| byte == 0x77));
    }

    /// R7 P2-8: sustained cycles of many CREDIT queueings plus simulated
    /// partial-write progress leave `outbound.len()` bounded by the
    /// compaction threshold rather than retaining every round's history
    /// (the pre-fix buffer would grow to 200 * 64 * 13 = 166_400 bytes).
    #[test]
    fn r7_sustained_partial_writes_and_credits_keep_outbound_bounded() {
        const CREDITS_PER_CYCLE: usize = 64;
        const FRAME_BYTES: usize = WIRE_HEADER_LEN + 4;
        let (mut att, _peer) = attach_stream_pair(5);
        let batch_bytes = CREDITS_PER_CYCLE * FRAME_BYTES;
        let mut max_after_compact = 0usize;
        let mut saw_drain_shrink = false;

        for cycle in 0..200u32 {
            for _ in 0..CREDITS_PER_CYCLE {
                att.queue_credit(cycle);
            }
            // Simulate a non-blocking flush that accepted a 3/4 prefix and
            // then hit WouldBlock; run the exact compaction the flush arm
            // runs. Early small queues do not meet the threshold and keep
            // their cursor; once the predicate fires the prefix is drained
            // and the cursor resets.
            att.out_sent = (att.outbound.len() * 3 / 4).max(att.out_sent);
            let before = att.outbound.len();
            att.compact_outbound();
            if att.outbound.len() < before {
                saw_drain_shrink = true;
            }
            max_after_compact = max_after_compact.max(att.outbound.len());
            assert!(att.out_sent <= att.outbound.len());
        }

        assert!(
            saw_drain_shrink,
            "the drain branch must reclaim a qualifying prefix at least once"
        );
        assert!(
            max_after_compact <= OUTBOUND_COMPACT_THRESHOLD + 2 * batch_bytes,
            "outbound retained written history: max_after_compact={max_after_compact}"
        );
        // Sanity: the raw queue volume this simulation generated is large.
        assert_eq!(200 * batch_bytes, 166_400);
    }

    #[test]
    fn herdr_attach_stream_partial_eof_reports_truncation() {
        let (mut att, mut peer) = attach_stream_pair(21);

        // A frame header declaring 10 payload bytes, but only 3 payload
        // bytes arrive before the core closes the socket.
        let mut truncated = [0_u8; WIRE_HEADER_LEN];
        truncated[0..4].copy_from_slice(&21_u32.to_le_bytes());
        truncated[4] = WIRE_DATA;
        truncated[5..9].copy_from_slice(&10_u32.to_le_bytes());
        peer.write_all(&truncated).expect("send partial header");
        peer.write_all(&[1_u8, 2, 3]).expect("send partial payload");
        assert_eq!(
            att.poll_frame().expect("incomplete frame waits for more"),
            None
        );

        drop(peer);
        // The session loop polls repeatedly; retry briefly so a heavily
        // loaded host cannot hide the just-closed EOF behind one WouldBlock.
        let mut truncation = None;
        for _ in 0..50 {
            match att.poll_frame() {
                Err(error) => {
                    truncation = Some(error);
                    break;
                }
                Ok(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        }
        let err = truncation.expect("EOF mid-frame must be a truncation error");
        assert_eq!(err.kind, GlobalErrorKind::Internal);
        assert!(err.message.contains("truncated frame"), "{}", err.message);
        assert!(err.message.contains("12 buffered"), "{}", err.message);
    }

    #[test]
    fn herdr_attach_stream_drop_completes_partial_frame_then_close_at_boundary() {
        let (mut att, mut peer) = attach_stream_pair(31);

        // Queue one CREDIT frame and simulate a flush that wrote only its
        // first 3 bytes before WouldBlock: those bytes are already in the
        // socket, `out_sent` accounts for them.
        att.queue_credit(0x1122_3344);
        let partial = att.outbound[..3].to_vec();
        att.stream
            .write_all(&partial)
            .expect("write first 3 credit bytes");
        att.out_sent = 3;
        assert_eq!(att.close_state, HerdrCloseState::Open);

        // Drop must finish the CREDIT tail with blocking writes and then emit
        // exactly one CLOSE at the clean frame boundary.
        drop(att);

        let (ch, kind, payload) = read_attach_test_frame(&mut peer).expect("completed credit");
        assert_eq!(ch, 31);
        assert_eq!(kind, WIRE_CREDIT);
        assert_eq!(payload, 0x1122_3344_u32.to_le_bytes());

        let (ch, kind, payload) = read_attach_test_frame(&mut peer).expect("boundary close");
        assert_eq!(ch, 31);
        assert_eq!(kind, WIRE_CLOSE);
        assert!(payload.is_empty());

        // The peer end is closed with the handle; no duplicate CLOSE follows.
        assert_eq!(read_attach_test_frame(&mut peer), None);
    }

    /// R4 required test 9 (P2-4): a JSON-RPC refusal carrying an adversarial
    /// message (raw C0/DEL controls, an embedded `Authorization: Basic`
    /// credential, a 300-char padding run) and a `busy` kind propagates
    /// through `client_for_address`'s Discovered branch — the branch that
    /// deliberately does NOT swallow non-`not_found` refusals — and through
    /// `check_observe_allowed`. The forwarded diagnostic classifies from the
    /// RAW kind (`busy` -> StateConflict) and is redacted, control-escaped
    /// and char-bounded. A 300-char unknown kind maps to Internal and is
    /// bounded to 64 chars plus the truncation marker.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn refused_busy_terminal_get_sanitizes_and_propagates_through_client_for_address() {
        let dir = temp_dir("shg-r4-busy");
        let sock = dir.0.join("busy.sock");
        let listener = UnixListener::bind(&sock).expect("bind busy mock socket");

        let secret = "dXNlcjpwYXNzLXNlY3JldA";
        // Sanitization payload FIRST so the 256-char bound keeps the
        // escaped/redacted prefix and drops the long padding tail.
        let evil_message = format!(
            "busy refusal\n\r\t\x1b[31m\x07\x7f Authorization: Basic {secret} | {}",
            "A".repeat(300)
        );
        let long_kind = "k".repeat(300);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut line = String::new();
                if std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .is_err()
                    || line.is_empty()
                {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).expect("valid rpc request");
                let method = req["method"].as_str().unwrap_or_default();
                if method == "__stop" {
                    let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n");
                    break;
                }
                let terminal = req["params"]["terminal"].as_str().unwrap_or_default();
                let (kind, message) = if terminal == "t2" {
                    (long_kind.as_str(), "long-kind probe")
                } else {
                    ("busy", evil_message.as_str())
                };
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": {
                        "code": -32_000,
                        "message": message,
                        "data": { "kind": kind }
                    }
                });
                let _ = stream.write_all(format!("{resp}\n").as_bytes());
            }
        });

        // 1) client_for_address(Discovered) propagates the busy refusal.
        let scope = SocketScope::Discovered(vec![sock.clone()]);
        let err = HerdrGlobalClient::client_for_address(&scope, "t1")
            .expect_err("busy terminal.get must propagate out of discovery");
        assert_eq!(err.kind, GlobalErrorKind::StateConflict, "{err}");
        assert!(
            err.message
                .starts_with("herdr-core terminal.get refused (busy): "),
            "unexpected forwarded prefix: {}",
            err.message
        );
        assert!(
            !err.message.contains(secret),
            "credential secret must be redacted in the propagated error: {}",
            err.message
        );
        assert!(
            err.message.contains("[redacted]"),
            "redaction marker expected in: {}",
            err.message
        );
        assert!(
            !err.message
                .chars()
                .any(|c| (c as u32) < 0x20 || c == '\u{7f}'),
            "no raw C0/DEL control may survive: {:?}",
            err.message
        );
        assert!(
            err.message.contains("\\n"),
            "newline must be escaped: {:?}",
            err.message
        );
        assert!(
            err.message.contains("\\r"),
            "CR must be escaped: {:?}",
            err.message
        );
        assert!(
            err.message.contains("\\t"),
            "tab must be escaped: {:?}",
            err.message
        );
        assert!(
            err.message.contains("\\u001b"),
            "ESC must be escaped: {:?}",
            err.message
        );
        assert!(
            err.message.contains("\\u0007"),
            "BEL must be escaped: {:?}",
            err.message
        );
        assert!(
            err.message.contains("\\u007f"),
            "DEL must be escaped: {:?}",
            err.message
        );
        // The fixed prefix is 40 chars; the detail is at most 256 kept chars
        // plus the 3-char truncation marker.
        assert!(
            err.message.chars().count() <= 40 + ATTACH_ERROR_TEXT_MAX_CHARS + 3,
            "forwarded error must be bounded, got {} chars: {}",
            err.message.chars().count(),
            err.message
        );

        // 2) check_observe_allowed maps the same refusal through call_rpc.
        let client = HerdrGlobalClient::at_socket(&sock);
        let observe_err = client
            .check_observe_allowed("t1", DiscoveryScope::All)
            .expect_err("observe gate must surface the busy refusal");
        assert_eq!(observe_err.kind, GlobalErrorKind::StateConflict);
        assert!(!observe_err.message.contains(secret));
        assert!(observe_err.message.contains("[redacted]"));
        assert!(
            !observe_err
                .message
                .chars()
                .any(|c| (c as u32) < 0x20 || c == '\u{7f}'),
            "observe error must be a single control-free line: {:?}",
            observe_err.message
        );

        // 3) A 300-char unknown kind classifies Internal and the kind token
        //    is bounded to 64 chars plus "...".
        let long_err = HerdrGlobalClient::client_for_address(&scope, "t2")
            .expect_err("long-kind refusal must propagate");
        assert_eq!(long_err.kind, GlobalErrorKind::Internal, "{long_err}");
        let expected_kind_fragment = format!("refused ({}...):", "k".repeat(64));
        assert!(
            long_err.message.contains(&expected_kind_fragment),
            "kind must be bounded to 64 chars + marker: {}",
            long_err.message
        );
        assert!(
            !long_err.message.contains(&"k".repeat(65)),
            "a 65-char raw kind run must not survive: {}",
            long_err.message
        );

        // Tear down the mock thread and its socket directory.
        let mut stop = std::os::unix::net::UnixStream::connect(&sock).expect("connect stop socket");
        stop.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"__stop\"}\n")
            .expect("write stop request");
        let mut stop_line = String::new();
        let _ = std::io::BufReader::new(&stop).read_line(&mut stop_line);
        server.join().expect("mock rpc server thread joined");
        drop(dir);
    }

    /// Fill a listening `AF_UNIX` socket's accept queue with non-blocking
    /// clients until a connect reports queue saturation. The returned client
    /// fds hold the queued slots; dropping them releases the connections.
    /// Uses the portable `nonblocking_unix_socket` helper so the saturation
    /// path compiles and behaves on every Unix target.
    ///
    /// R14 M1 saturation signal differs by kernel: Linux/Android report
    /// `EAGAIN` for a full backlog; Darwin/BSD XNU report `ECONNREFUSED`
    /// (and may also report `EAGAIN`), so both are accepted there and the
    /// helper never panics on `ECONNREFUSED`.
    ///
    /// R15-2: returns the EXACT saturation `Errno` observed on this run
    /// (strictly `AGAIN` on Linux/Android; `CONNREFUSED` or `AGAIN` on the
    /// other Unix targets). The assertion/recovery dispatch keys off that
    /// runtime value instead of a compile-time `cfg`, so the unified helper
    /// arms compile and are clippy-clean on every target.
    fn fill_unix_backlog(
        addr: &rustix::net::SocketAddrUnix,
    ) -> (Vec<rustix::fd::OwnedFd>, rustix::io::Errno) {
        let mut prefill = Vec::new();
        let mut saturation_errno: Option<rustix::io::Errno> = None;
        for _ in 0..64 {
            let client = nonblocking_unix_socket().expect("prefill client socket");
            match rustix::net::connect(&client, addr) {
                Ok(()) => prefill.push(client),
                // Linux/Android: a saturated accept queue surfaces as EAGAIN.
                #[cfg(any(target_os = "linux", target_os = "android"))]
                Err(rustix::io::Errno::AGAIN) => {
                    saturation_errno = Some(rustix::io::Errno::AGAIN);
                    drop(client);
                    break;
                }
                // Darwin/BSD: XNU returns ECONNREFUSED for a full queue (and
                // for a stale socket); EAGAIN is accepted as saturation too.
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                Err(err @ (rustix::io::Errno::CONNREFUSED | rustix::io::Errno::AGAIN)) => {
                    saturation_errno = Some(err);
                    drop(client);
                    break;
                }
                Err(err) => panic!("unexpected prefill connect error: {err}"),
            }
        }
        let saturation_errno = saturation_errno.expect(
            "a backlog=1 listener with no accepts must saturate \
             (EAGAIN on Linux/Android; ECONNREFUSED/EAGAIN on Darwin/BSD)",
        );
        assert!(
            !prefill.is_empty(),
            "at least one queued prefill connection"
        );
        (prefill, saturation_errno)
    }

    /// R12 F3 / R14 M1 / R15-2: a `AF_UNIX` listener whose one-slot accept
    /// queue is saturated and never accepted must make the bounded connector
    /// fail at the deadline when the observed saturation errno is `AGAIN`
    /// (Linux/Android: `TimedOut`, ~150 ms) or immediately with
    /// `ConnectionRefused` when the observed errno is `CONNREFUSED`
    /// (Darwin/BSD XNU full-queue semantics), never block the worker thread;
    /// `open_with_limit` maps the failure to `GlobalErrorKind::Unavailable`.
    /// The kind/elapsed assertions dispatch on the runtime-observed errno via
    /// the unified helpers below (both arms compile on every target).
    #[test]
    fn r12_connect_unix_deadline_full_backlog_times_out() {
        use rustix::net::{SocketAddrUnix, bind, listen};

        let dir = temp_dir("r12-uds-backlog");
        let sock = dir.0.join("backlog.sock");
        let addr = SocketAddrUnix::new(&sock).expect("unix addr");

        // Listener with a one-slot accept queue and ZERO accepts.
        let listener = nonblocking_unix_socket().expect("listener socket");
        bind(&listener, &addr).expect("bind backlog listener");
        listen(&listener, 1).expect("listen backlog 1");

        // Saturate the accept queue deterministically and capture the exact
        // saturation errno (EAGAIN on Linux; CONNREFUSED/EAGAIN on Darwin).
        let (prefill, saturation_errno) = fill_unix_backlog(&addr);

        // The bounded connector must fail within the budget and never block.
        let start = Instant::now();
        let connect_err = connect_unix_deadline(&sock, Instant::now() + Duration::from_millis(150))
            .expect_err("full-backlog connect must fail");
        let connect_elapsed = start.elapsed();
        r14_assert_backlog_connector_error(saturation_errno, &connect_err, connect_elapsed);

        // The attach entry point maps the same failure to Unavailable.
        let start = Instant::now();
        let attach_err = HerdrAttachStream::open_with_limit(
            &sock,
            "r12-backlog-term",
            80,
            24,
            Duration::from_millis(150),
        )
        .expect_err("attach open against a saturated backlog must fail");
        let attach_elapsed = start.elapsed();
        assert_eq!(
            attach_err.kind,
            GlobalErrorKind::Unavailable,
            "{attach_err}"
        );
        r14_assert_backlog_open_limit_elapsed(saturation_errno, attach_elapsed);

        drop(prefill);
        drop(listener);
    }

    /// R15-2: single saturation-errno dispatcher for the bounded connector's
    /// error kind and elapsed window. The errno is the one OBSERVED by
    /// [`fill_unix_backlog`] on this run, so the assertions track the exact
    /// kernel signal rather than the compile target. `AGAIN` means the
    /// connector retried to the 150 ms deadline -> `TimedOut` inside
    /// `[120 ms, 1 s]`; `CONNREFUSED` means the immediate XNU refusal ->
    /// `ConnectionRefused` within 1 s. Both arms are compiled and referenced
    /// on every target (the recovery test dispatches the same errno).
    fn r14_assert_backlog_connector_error(
        saturation_errno: rustix::io::Errno,
        err: &std::io::Error,
        elapsed: Duration,
    ) {
        match saturation_errno {
            rustix::io::Errno::AGAIN => {
                assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
                assert!(
                    elapsed >= Duration::from_millis(120),
                    "deadline must be honored (elapsed {elapsed:?} < 120 ms)"
                );
                assert!(
                    elapsed <= Duration::from_secs(1),
                    "connect must not pin the thread past the deadline (elapsed {elapsed:?})"
                );
            }
            rustix::io::Errno::CONNREFUSED => {
                assert_eq!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionRefused,
                    "observed saturation errno was CONNREFUSED; the connector must fail \
                     immediately with ConnectionRefused, got {err}"
                );
                assert!(
                    elapsed <= Duration::from_secs(1),
                    "the refused connect must not block (elapsed {elapsed:?})"
                );
            }
            other => {
                unreachable!("fill_unix_backlog only returns AGAIN or CONNREFUSED, got {other}")
            }
        }
    }

    /// R15-2: single saturation-errno dispatcher for the `open_with_limit`
    /// elapsed bound. `AGAIN` honors the 150 ms deadline window
    /// `[120 ms, 1 s]`; `CONNREFUSED` returns promptly within 1 s.
    fn r14_assert_backlog_open_limit_elapsed(
        saturation_errno: rustix::io::Errno,
        elapsed: Duration,
    ) {
        match saturation_errno {
            rustix::io::Errno::AGAIN => {
                assert!(
                    elapsed >= Duration::from_millis(120) && elapsed <= Duration::from_secs(1),
                    "open_with_limit must honor the 150 ms deadline (elapsed {elapsed:?})"
                );
            }
            rustix::io::Errno::CONNREFUSED => {
                assert!(
                    elapsed <= Duration::from_secs(1),
                    "open_with_limit must return promptly on the immediate refusal \
                     (elapsed {elapsed:?})"
                );
            }
            other => {
                unreachable!("fill_unix_backlog only returns AGAIN or CONNREFUSED, got {other}")
            }
        }
    }

    /// R12 F3 / R13 F6 / R14 M1+M5 / R15-2: with the accept queue provably
    /// saturated (the fill helper observes the saturation signal), a
    /// delayed accept frees slots and the bounded connector recovers with
    /// the 13-byte `b"r13-recovered"` liveness payload.
    ///
    /// R15-2 dispatches on the OBSERVED saturation errno with no `cfg`
    /// hiding either recovery helper, so both the `AGAIN` rendezvous tooth
    /// and the `CONNREFUSED` drain-rendezvous tooth compile and are
    /// clippy-clean on Linux and macOS alike (on this Linux host the fill
    /// observes `AGAIN`, so the EAGAIN path executes; the CONNREFUSED path
    /// is compile-covered and runs on Darwin/BSD where XNU reports
    /// `ECONNREFUSED`).
    ///
    /// `AGAIN` uses the R14 M5 deterministic `EAGAIN` rendezvous: the
    /// connector's `on_eagain` hook counts retries and signals the acceptor
    /// once immediately before its first backoff sleep; the acceptor waits
    /// for that signal before its 60 ms settle, making the
    /// `elapsed >= 50 ms` lower bound scheduler-immune. `CONNREFUSED` first
    /// observes the immediate `ConnectionRefused` on the saturated queue
    /// (preserving `ConnectUnreachable`), then the acceptor drains the
    /// prefill peers FIFO and signals drain-complete over an mpsc BEFORE the
    /// main thread issues the recovery connect.
    #[test]
    fn r12_connect_unix_deadline_delayed_accept_recovers() {
        use rustix::net::{SocketAddrUnix, bind, listen};

        let dir = temp_dir("r12-uds-recover");
        let sock = dir.0.join("recover.sock");
        let addr = SocketAddrUnix::new(&sock).expect("unix addr");

        let listener = nonblocking_unix_socket().expect("listener socket");
        bind(&listener, &addr).expect("bind recovery listener");
        listen(&listener, 1).expect("listen backlog 1");

        // Fill the queue until a connect observes saturation — strict proof
        // the connector below must enter its retry/refusal path.
        // `prefill.len()` is the exact number of queued prefill peers the
        // acceptor must drain before the connector's own connection can be
        // accepted unambiguously.
        let (prefill, saturation_errno) = fill_unix_backlog(&addr);
        let prefill_len = prefill.len();
        assert!(prefill_len >= 1, "fill helper must queue at least one peer");

        match saturation_errno {
            rustix::io::Errno::AGAIN => {
                r14_recover_eagain_rendezvous(&sock, &listener, prefill_len);
            }
            rustix::io::Errno::CONNREFUSED => {
                r14_recover_connrefused_then_recover(&sock, &listener, prefill_len);
            }
            other => {
                unreachable!("fill_unix_backlog only returns AGAIN or CONNREFUSED, got {other}")
            }
        }

        drop(prefill);
        drop(listener);
    }

    /// R14 M5 / R15-2 `AGAIN` recovery tooth with a deterministic EAGAIN
    /// rendezvous (compiled on every target; selected at runtime when the
    /// fill observed `AGAIN`). The acceptor thread waits for the connector's
    /// first EAGAIN hook signal, settles 60 ms, drains exactly `prefill_len`
    /// queued prefill accepts (FIFO), then accepts the retrying connector
    /// as the NEXT connection and writes `b"r13-recovered"`.
    fn r14_recover_eagain_rendezvous(
        sock: &Path,
        listener: &rustix::fd::OwnedFd,
        prefill_len: usize,
    ) {
        use rustix::net::accept;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
        use std::sync::mpsc;

        let retries = Arc::new(AtomicUsize::new(0));
        let signaled_once = Arc::new(AtomicBool::new(false));
        let (eagain_tx, eagain_rx) = mpsc::channel::<()>();

        // The acceptor owns a dup of the listener fd (dup shares the
        // non-blocking open-file flag, so accepts are polled with short
        // retries).
        let acceptor_listener =
            rustix::io::dup(listener).expect("dup listener for the acceptor thread");
        let acceptor = std::thread::spawn(move || {
            // R14 M5: rendezvous on the connector's FIRST EAGAIN hook, which
            // fires immediately before its 10 ms backoff. Only then settle
            // 60 ms: the elapsed lower bound is driven by this wait rather
            // than by scheduler luck on a fixed sleep.
            eagain_rx
                .recv()
                .expect("connector EAGAIN rendezvous signal must arrive");
            std::thread::sleep(Duration::from_millis(60));

            // Drain the N prefill connections queued at fill time. FIFO order
            // plus the fixed count makes these accepts return only prefill
            // peers: the connector cannot enqueue until a drain accept frees
            // a slot, and any retry that succeeds then queues behind all
            // remaining prefill entries.
            let mut drained = Vec::with_capacity(prefill_len);
            for _ in 0..prefill_len {
                let mut accepted = None;
                for _ in 0..200 {
                    match accept(&acceptor_listener) {
                        Ok(stream) => {
                            accepted = Some(stream);
                            break;
                        }
                        Err(rustix::io::Errno::AGAIN) => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("drain prefill accept failed: {err}"),
                    }
                }
                drained.push(accepted.expect("a queued prefill connection to drain"));
            }

            // The next accepted connection is the retrying connector.
            let connector_server = {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut found = None;
                while Instant::now() < deadline {
                    match accept(&acceptor_listener) {
                        Ok(stream) => {
                            found = Some(stream);
                            break;
                        }
                        Err(rustix::io::Errno::AGAIN) => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("recovered connector accept failed: {err}"),
                    }
                }
                found.expect("the recovered connector connection to be accepted")
            };
            rustix::io::write(&connector_server, b"r13-recovered")
                .expect("write liveness byte to the recovered server end");
            // `drained` and `connector_server` drop at thread exit, after the
            // write has been handed to the kernel socket buffer.
        });

        let retries_for_hook = Arc::clone(&retries);
        let signaled_for_hook = Arc::clone(&signaled_once);
        let start = Instant::now();
        let mut stream =
            connect_unix_deadline_inner(sock, Instant::now() + Duration::from_secs(2), move || {
                retries_for_hook.fetch_add(1, AtomicOrdering::Relaxed);
                // Signal the acceptor exactly once; later EAGAIN retries only
                // bump the counter.
                if !signaled_for_hook.swap(true, AtomicOrdering::AcqRel) {
                    let _ = eagain_tx.send(());
                }
            })
            .expect("connect must recover after the deterministic accept rendezvous");
        let elapsed = start.elapsed();
        assert!(
            retries.load(AtomicOrdering::Acquire) >= 1,
            "the EAGAIN hook must observe at least one full-queue retry"
        );
        assert!(
            elapsed >= Duration::from_millis(50),
            "the rendezvous plus 60 ms settle must make recovery take >= 50 ms; \
             elapsed={elapsed:?} is too short"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "recovery should follow the ~60 ms accept, got {elapsed:?}"
        );

        // Bounded read: if the accepted peer were ever the wrong connection,
        // this fails in 5 s instead of hanging the whole test binary.
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set liveness read timeout");
        let mut liveness = [0_u8; 13];
        stream
            .read_exact(&mut liveness)
            .expect("read the liveness payload from the recovered client stream");
        assert_eq!(&liveness, b"r13-recovered");

        acceptor.join().expect("acceptor thread joined");

        // The returned stream is a live, owned UnixStream; switching it to
        // non-blocking mode also proves the fd is valid.
        stream
            .set_nonblocking(true)
            .expect("returned stream must be a live UnixStream");
        drop(stream);
    }

    /// R15-2 `CONNREFUSED` recovery tooth (the former cfg-gated BSD tooth,
    /// now compiled on every target and selected at runtime when the fill
    /// observed `CONNREFUSED`). While the queue is still saturated the
    /// connector must fail IMMEDIATELY with `ConnectionRefused` (XNU
    /// full-backlog semantics, preserving `ConnectUnreachable` and never
    /// retrying); then the acceptor drains `prefill_len` queued peers FIFO
    /// and signals drain-complete over an mpsc channel ONLY after the last
    /// prefill accept is held — the R15 drain race fix: the main thread
    /// waits on `drained_rx` before issuing the recovery connect, so that
    /// connect can never race the final prefill drain. The acceptor then
    /// accepts the post-drain connector and writes `b"r13-recovered"`.
    fn r14_recover_connrefused_then_recover(
        sock: &Path,
        listener: &rustix::fd::OwnedFd,
        prefill_len: usize,
    ) {
        use rustix::net::accept;
        use std::sync::mpsc;

        // (i) First connector against the still-saturated queue: immediate
        // ConnectionRefused, non-blocking.
        let start = Instant::now();
        let refused = connect_unix_deadline(sock, Instant::now() + Duration::from_secs(2))
            .expect_err("a saturated CONNREFUSED queue must refuse immediately");
        let refused_elapsed = start.elapsed();
        assert_eq!(
            refused.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "CONNREFUSED saturation must surface ConnectionRefused, got {refused}"
        );
        assert!(
            refused_elapsed <= Duration::from_secs(1),
            "the refused connect must be non-blocking; took {refused_elapsed:?}"
        );

        // (ii) Drain-complete rendezvous. The sender moves into the acceptor
        // thread; the receiver stays on the main thread.
        let (drained_tx, drained_rx) = mpsc::channel::<()>();

        let acceptor_listener =
            rustix::io::dup(listener).expect("dup listener for the acceptor thread");
        let acceptor = std::thread::spawn(move || {
            // Drain the N prefill queued peers (FIFO, fixed count).
            let mut drained = Vec::with_capacity(prefill_len);
            for _ in 0..prefill_len {
                let mut accepted = None;
                for _ in 0..200 {
                    match accept(&acceptor_listener) {
                        Ok(stream) => {
                            accepted = Some(stream);
                            break;
                        }
                        // XNU may report either saturation errno on accept.
                        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::CONNREFUSED) => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("drain prefill accept failed: {err}"),
                    }
                }
                drained.push(accepted.expect("a queued prefill connection to drain"));
            }

            // (iii) Every prefill peer is accepted and held (`drained` keeps
            // the fds alive until thread exit): only now signal the main
            // thread that the backlog is drained.
            drained_tx.send(()).expect("signal prefill backlog drained");

            // The next accepted connection is the clean post-drain connector.
            let connector_server = {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut found = None;
                while Instant::now() < deadline {
                    match accept(&acceptor_listener) {
                        Ok(stream) => {
                            found = Some(stream);
                            break;
                        }
                        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::CONNREFUSED) => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("recovered connector accept failed: {err}"),
                    }
                }
                found.expect("the subsequent connector connection to be accepted")
            };
            rustix::io::write(&connector_server, b"r13-recovered")
                .expect("write liveness byte to the recovered server end");
            // `drained` and `connector_server` drop at thread exit, after the
            // write has been handed to the kernel socket buffer.
        });

        // (iv) Wait for the drain rendezvous BEFORE the recovery connect. A
        // 5 s bound turns a broken acceptor into a failing test instead of a
        // hang.
        drained_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("acceptor must drain prefill peers before recovery connect");

        let start = Instant::now();
        let mut stream = connect_unix_deadline(sock, Instant::now() + Duration::from_secs(2))
            .expect("the post-drain connect must succeed cleanly");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "the clean connect after the drain must be prompt; got {elapsed:?}"
        );

        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set liveness read timeout");
        let mut liveness = [0_u8; 13];
        stream
            .read_exact(&mut liveness)
            .expect("read the liveness payload from the recovered client stream");
        assert_eq!(&liveness, b"r13-recovered");

        acceptor.join().expect("acceptor thread joined");
        stream
            .set_nonblocking(true)
            .expect("returned stream must be a live UnixStream");
        drop(stream);
    }

    #[test]
    fn probe_address_distinguishes_found_missing_and_transport_error() {
        let dir = temp_dir("shg-probe-addr");
        let missing_sock = dir.0.join("missing.sock");
        assert!(
            !HerdrGlobalClient::at_socket(&missing_sock)
                .probe_address("orb/t1")
                .expect("missing socket should probe false")
        );

        let sock = dir.0.join("herdr.sock");
        let listener = UnixListener::bind(&sock).expect("bind probe mock socket");
        let server = std::thread::spawn(move || {
            for (step, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else {
                    break;
                };
                let mut line = String::new();
                if std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .is_err()
                    || line.is_empty()
                {
                    break;
                }
                let req: Value = serde_json::from_str(&line).expect("valid rpc");
                let terminal = req["params"]["terminal"].as_str().unwrap_or_default();
                match terminal {
                    "orb/found" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "result": { "address": "orb/found", "status": { "state": "idle" }, "labels": {}, "turn": 1 }
                        });
                        let _ = stream.write_all(format!("{resp}\n").as_bytes());
                    }
                    "orb/absent" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "error": { "code": -32_000, "message": "not found", "data": { "kind": "not_found" } }
                        });
                        let _ = stream.write_all(format!("{resp}\n").as_bytes());
                    }
                    "orb/unknown_machine" => {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "error": { "code": -32_000, "message": "unknown machine", "data": { "kind": "machine_unknown" } }
                        });
                        let _ = stream.write_all(format!("{resp}\n").as_bytes());
                    }
                    "orb/broken" => {
                        // Drop stream immediately without reply -> transport error.
                        drop(stream);
                        break;
                    }
                    _ => {}
                }
                if step >= 3 {
                    break;
                }
            }
        });

        let client = HerdrGlobalClient::at_socket(&sock);
        assert!(client.probe_address("orb/found").expect("found"));
        assert!(!client.probe_address("orb/absent").expect("not_found"));
        assert!(
            !client
                .probe_address("orb/unknown_machine")
                .expect("machine_unknown")
        );
        let err = client
            .probe_address("orb/broken")
            .expect_err("EOF without reply must error rather than probe false");
        assert_eq!(err.kind, GlobalErrorKind::Unavailable);
        server.join().unwrap();
    }
}
