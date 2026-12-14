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
