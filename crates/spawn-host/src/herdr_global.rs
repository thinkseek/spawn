//! Zero-invasion global Herdr (`herdr-core` / `spawn-hc`) discovery and control client.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{BufRead as _, IoSlice, Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use spawn_core::agent_events::{
    AgentEngine, CanonicalEventKey, EventFidelity, EventOrigin, FusedAgentEvent, FusedEventKind,
    FusedEventsReport, ObservabilitySource, SessionAttachment, SessionDiscoveryStatus,
    SummaryInput, TerminalTelemetrySummary, fuse_all_agent_events, parse_session_lines,
    slice_events_after_key, summarize_agent_observability,
};
use spawn_core::port::{AgentReading, AgentStatus, KeyGuard, KeySendError, TerminalError};
use spawn_core::tui::{
    DiscoveredTerminal, ExitCause, InterruptOutcome, InterruptReport, KeyChord, KeyChordSequence,
    RawPlainSnapshot, RawStyledSnapshot, ScreenGuard, SnapshotObservation, TerminalAddress,
    TerminalLiveState, TerminalOrigin, TuiAction, TuiActionOutcome, TuiSnapshot, WaitOutcome,
    WaitReason,
};

use crate::herdr_witness::{OscStatus, ProcSnapshot, inspect_process_tree_in, observe_in};
use crate::session_discovery::{
    MAX_SESSION_READ_BYTES, discover_session_cached_in, read_session_tail_lines,
};

const CALL_LIMIT: Duration = Duration::from_secs(10);
const CAPTURE_LIMIT: Duration = Duration::from_secs(15);
const WRITE_LIMIT: Duration = Duration::from_secs(20);
const WAIT_BUFFER: Duration = Duration::from_secs(5);
const DROP_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);

const WIRE_HEADER_LEN: usize = 9;
const WIRE_DATA: u8 = 0;
const WIRE_CREDIT: u8 = 1;
const WIRE_CLOSE: u8 = 2;
const WIRE_RESIZE: u8 = 3;
const MAX_WIRE_PAYLOAD: usize = 16 << 20;
const MAX_PAINT_BYTES: usize = 2 << 20;
const MAX_HELLO_LINE_BYTES: usize = 64 * 1024;
const OUTBOUND_COMPACT_THRESHOLD: usize = 4096;
const MAX_ATTACH_OUTBOUND_QUEUE: usize = 1024 * 1024;
const ATTACH_ERROR_TEXT_MAX_CHARS: usize = 256;
const ATTACH_ERROR_KIND_MAX_CHARS: usize = 64;

fn escape_single_line_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Single-pass redact -> escape C0/DEL -> char-truncate so untrusted daemon replies stay safe.
fn bounded_attach_text(text: &str, max_chars: usize) -> String {
    let escaped = escape_single_line_controls(&spawn_core::redact::redact(text));
    let mut chars = escaped.chars();
    let mut kept: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        kept.push_str("...");
    }
    kept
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

    fn internal(msg: impl Into<String>) -> Self {
        Self::new(GlobalErrorKind::Internal, msg)
    }

    fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(GlobalErrorKind::Unavailable, msg)
    }

    fn invalid(msg: impl Into<String>) -> Self {
        Self::new(GlobalErrorKind::InvalidParams, msg)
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
pub(crate) enum RpcFailure {
    Refused { kind: String, message: String },
    ConnectUnreachable(GlobalHerdrError),
    EmptyReply(GlobalHerdrError),
    Other(GlobalHerdrError),
}

impl RpcFailure {
    fn into_error(self, method: &str) -> GlobalHerdrError {
        match self {
            Self::Refused { kind, message } => {
                // Classify on raw kind before single-pass sanitize + truncate.
                let mapped = match kind.as_str() {
                    "not_found" | "machine_unknown" => GlobalErrorKind::NotFound,
                    "invalid_params" => GlobalErrorKind::InvalidParams,
                    "blocked" | "status_mismatch" | "finished" | "busy" => {
                        GlobalErrorKind::StateConflict
                    }
                    "unavailable" | "timeout" => GlobalErrorKind::Unavailable,
                    _ => GlobalErrorKind::Internal,
                };
                GlobalHerdrError::new(
                    mapped,
                    format!(
                        "herdr-core {method} refused ({}): {}",
                        bounded_attach_text(&kind, ATTACH_ERROR_KIND_MAX_CHARS),
                        bounded_attach_text(&message, ATTACH_ERROR_TEXT_MAX_CHARS),
                    ),
                )
            }
            Self::ConnectUnreachable(err) | Self::EmptyReply(err) | Self::Other(err) => err,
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

fn parse_address(address: &str) -> Result<(), GlobalHerdrError> {
    TerminalAddress::parse(address)
        .map(|_| ())
        .map_err(GlobalHerdrError::invalid)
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
                return Err(GlobalHerdrError::invalid(
                    "invalid_params: --socket path must not be empty",
                ));
            }
            return Ok(Self::Explicit(path.to_path_buf()));
        }
        if let Some(sock) = env.hc_socket.as_ref().filter(|v| !v.as_os_str().is_empty()) {
            return Ok(Self::Explicit(sock.clone()));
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
            Ok(e) => e,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(GlobalHerdrError::internal(format!(
                    "read herdr runtime dir {}: {err}",
                    runtime_dir.display()
                )));
            }
        };
        let mut sockets = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|err| {
                    GlobalHerdrError::internal(format!(
                        "iterate herdr runtime dir {}: {err}",
                        runtime_dir.display()
                    ))
                })?
                .path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("sock"))
                && !is_holder_socket(&path)
            {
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
                let procs = ProcSnapshot::capture();
                let mut merged = Vec::new();
                for sock in socks {
                    match Self::at_socket(sock).discover_raw_with(
                        include_exited,
                        visibility,
                        &procs,
                    ) {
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
    pub fn client_for_address(
        scope: &SocketScope,
        address: &str,
    ) -> Result<Self, GlobalHerdrError> {
        parse_address(address)?;
        let SocketScope::Discovered(socks) = scope else {
            let SocketScope::Explicit(sock) = scope else {
                unreachable!()
            };
            return Ok(Self::at_socket(sock));
        };
        if socks.is_empty() {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::NotFound,
                format!("not_found: no live herdr-core socket found for terminal {address}"),
            ));
        }
        let mut matches = Vec::new();
        for sock in socks {
            let client = Self::at_socket(sock);
            if client.probe_address(address)? {
                matches.push(client);
            }
        }
        match matches.len() {
            0 => Err(GlobalHerdrError::new(
                GlobalErrorKind::NotFound,
                format!("not_found: terminal {address} not found on any live herdr-core socket"),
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

    /// Read-only probe checking whether `address` is owned by this Herdr socket.
    pub fn probe_address(&self, address: &str) -> Result<bool, GlobalHerdrError> {
        parse_address(address)?;
        match self.call_rpc_raw("terminal.get", &json!({ "terminal": address }), CALL_LIMIT) {
            Ok(_) => Ok(true),
            Err(RpcFailure::ConnectUnreachable(_)) => Ok(false),
            Err(err) if err.is_not_found() => Ok(false),
            Err(err) => Err(err.into_error("terminal.get")),
        }
    }

    fn get_terminal_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
        verb: &str,
    ) -> Result<(Value, BTreeMap<String, String>, TerminalOrigin), GlobalHerdrError> {
        parse_address(address)?;
        let info = self.call_rpc("terminal.get", &json!({ "terminal": address }), CALL_LIMIT)?;
        let labels = parse_labels(&info["labels"]);
        let origin = TerminalOrigin::from_labels(&labels);
        if visibility == DiscoveryScope::SpawnManagedOnly
            && !matches!(origin, TerminalOrigin::SpawnManaged { .. })
        {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::ForbiddenExternal,
                format!("forbidden: read-only viewer cannot {verb} external terminal {address}"),
            ));
        }
        Ok((info, labels, origin))
    }

    /// Reads ownership and labels for `address` without viewer filtering.
    pub fn terminal_labels(
        &self,
        address: &str,
    ) -> Result<(TerminalOrigin, BTreeMap<String, String>), GlobalHerdrError> {
        let (_, labels, origin) =
            self.get_terminal_scoped(address, DiscoveryScope::All, "inspect")?;
        Ok((origin, labels))
    }

    /// Lightweight existence + visibility gate for the WebSocket observe path.
    pub fn check_observe_allowed(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<(), GlobalHerdrError> {
        self.get_terminal_scoped(address, visibility, "observe")?;
        Ok(())
    }

    /// Authorization + controllability gate for a native interactive attach.
    pub fn check_interactive_allowed(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<(), GlobalHerdrError> {
        let (_, labels, _) = self.get_terminal_scoped(address, visibility, "interact with")?;
        if labels.get("spawn.control").map(String::as_str) == Some("observe_only") {
            return Err(GlobalHerdrError::new(
                GlobalErrorKind::StateConflict,
                format!("observe_only: terminal {address} has no controllable input channel"),
            ));
        }
        Ok(())
    }

    /// Discovers terminals visible on this `herdr-core` honoring `visibility`.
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
        self.discover_raw_with(include_exited, visibility, &ProcSnapshot::capture())
    }

    fn discover_raw_with(
        &self,
        include_exited: bool,
        visibility: DiscoveryScope,
        procs: &ProcSnapshot,
    ) -> Result<Vec<DiscoveredTerminal>, RpcFailure> {
        let listed = self.call_rpc_raw(
            "terminal.list",
            &json!({ "all": include_exited }),
            CALL_LIMIT,
        )?;
        let Some(items) = listed["terminals"].as_array() else {
            return Err(RpcFailure::Other(GlobalHerdrError::internal(format!(
                "terminal.list missing terminals array: {listed}"
            ))));
        };
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if let Some(entry) = self.build_discovered_terminal(item, visibility, procs)? {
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
            return Err(RpcFailure::Other(GlobalHerdrError::internal(format!(
                "terminal.list item missing non-empty address: {item}"
            ))));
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
        let (is_live, pid) = match state {
            TerminalLiveState::Live { pid } => (true, pid),
            TerminalLiveState::Exited { .. } => (false, None),
        };
        let osc_status = OscStatus::from_json(&item["status"]);
        let fallback = || {
            osc_status
                .as_ref()
                .map_or_else(crate::herdr_witness::no_agent, osc_fallback_reading)
        };
        let (reading, screen_preview) = if is_live && machine.is_none() {
            match self.call_rpc_raw(
                "terminal.read",
                &json!({ "terminal": address, "lines": 0 }),
                CAPTURE_LIMIT,
            ) {
                Ok(read) => {
                    let raw_text = read["text"].as_str().unwrap_or_default();
                    let preview = spawn_core::tui::extract_screen_preview(raw_text);
                    (
                        resolve_reading_in(procs, pid, raw_text, osc_status.as_ref()),
                        preview,
                    )
                }
                Err(err) if err.is_transient_missing() => (fallback(), None),
                Err(err) => return Err(RpcFailure::Other(err.into_error("terminal.read"))),
            }
        } else {
            (fallback(), None)
        };
        let engine_hint = reading.agent.as_deref().and_then(AgentEngine::generic);
        let (session, telemetry) = build_terminal_telemetry_in(
            procs,
            is_live,
            machine.is_none(),
            pid,
            engine_hint.as_ref(),
        );

        let mut discovered = DiscoveredTerminal {
            structured_driver: false,
            driver_kind: None,
            address,
            machine,
            name: item["name"].as_str().map(str::to_string),
            origin,
            state,
            cwd: item["cwd"].as_str().unwrap_or_default().to_string(),
            title: spawn_core::tui::sanitize_title(item["title"].as_str().unwrap_or_default()),
            argv: item["argv"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            labels,
            cols: u16::try_from(item["cols"].as_u64().unwrap_or(0)).unwrap_or(0),
            rows: u16::try_from(item["rows"].as_u64().unwrap_or(0)).unwrap_or(0),
            agent: reading
                .agent
                .as_deref()
                .map(spawn_core::tui::sanitize_title)
                .filter(|s| !s.is_empty()),
            agent_status: reading.status,
            agent_phase: None,
            current_activity: None,
            screen_preview,
            session,
            telemetry,
            turn: item["turn"].as_u64().unwrap_or(0),
            keep: item["keep"].as_bool().unwrap_or(false),
        };
        discovered.redact_metadata();
        Ok(Some(discovered))
    }

    /// Captures a structured [`TuiSnapshot`] across any local or federated terminal.
    pub fn snapshot(&self, address: &str) -> Result<TuiSnapshot, GlobalHerdrError> {
        self.snapshot_scoped(address, DiscoveryScope::All)
    }

    /// Captures a structured [`TuiSnapshot`] while enforcing `visibility`.
    pub fn snapshot_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<TuiSnapshot, GlobalHerdrError> {
        let procs = ProcSnapshot::capture();
        Ok(self
            .capture_snapshot_meta_in(&procs, address, visibility, "snapshot")?
            .0)
    }

    /// Resolves a terminal's [`TerminalOrigin`] while enforcing `visibility`.
    pub fn terminal_origin_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<TerminalOrigin, GlobalHerdrError> {
        Ok(self.get_terminal_scoped(address, visibility, "inspect")?.2)
    }

    /// Captures a structured [`TuiSnapshot`] alongside the terminal's [`TerminalOrigin`].
    pub fn inspect_terminal_scoped(
        &self,
        address: &str,
        visibility: DiscoveryScope,
    ) -> Result<(TuiSnapshot, TerminalOrigin), GlobalHerdrError> {
        let procs = ProcSnapshot::capture();
        let (snap, origin, ..) =
            self.capture_snapshot_meta_in(&procs, address, visibility, "inspect")?;
        Ok((snap, origin))
    }

    /// Returns incremental fused events strictly newer than `after_key`, alongside
    /// `/proc` telemetry and the `AgentObservabilitySummary` record.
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
        let process_tree = (is_live && is_local)
            .then(|| pid.and_then(|p| inspect_process_tree_in(&procs, p)))
            .flatten();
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
                .contains(&ObservabilitySource::NativeSession)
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
        verb: &str,
    ) -> Result<(TuiSnapshot, TerminalOrigin, Option<u32>, bool, bool), GlobalHerdrError> {
        let (info, _, origin) = self.get_terminal_scoped(address, visibility, verb)?;
        let resolved_addr = info["address"].as_str().unwrap_or(address);
        let cols = u16::try_from(info["cols"].as_u64().unwrap_or(0)).unwrap_or(0);
        let rows = u16::try_from(info["rows"].as_u64().unwrap_or(0)).unwrap_or(0);
        let live_state = parse_live_state(&info)?;
        let (is_live, pid) = match &live_state {
            TerminalLiveState::Live { pid } => (true, *pid),
            TerminalLiveState::Exited { .. } => (false, None),
        };
        // Never use a federated remote terminal's PID to inspect local `/proc` or sessions.
        let local_pid = split_machine(resolved_addr)
            .is_none()
            .then_some(pid)
            .flatten();
        let osc_status = OscStatus::from_json(&info["status"]);
        let has_osc = osc_status.is_some();
        let title = info["title"].as_str().map(spawn_core::tui::sanitize_title);

        if is_live && let Some(raw_vt) = self.capture_styled_vt(resolved_addr, cols, rows)? {
            let snap = TuiSnapshot::from_styled_vt_observed(
                RawStyledSnapshot {
                    address: resolved_addr,
                    cols,
                    rows,
                    live_state,
                    title: title.as_deref(),
                    raw_vt: &raw_vt,
                },
                |plain_lines| {
                    let reading = resolve_reading_in(
                        procs,
                        local_pid,
                        &plain_lines.join("\n"),
                        osc_status.as_ref(),
                    );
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
            title: title.as_deref(),
            raw_text,
            agent: reading.agent.as_deref(),
            agent_status: reading.status,
            rule: reading.rule.as_deref(),
            blocker_visible: reading.blocker_visible,
        });
        Ok((snap, origin, local_pid, is_live, has_osc))
    }

    /// Executes a single [`TuiAction`] against a live terminal.
    pub fn execute(
        &self,
        address: &str,
        action: &TuiAction,
    ) -> Result<TuiActionOutcome, GlobalHerdrError> {
        parse_address(address)?;
        if matches!(
            action,
            TuiAction::SendText { .. } | TuiAction::SendKeys { .. } | TuiAction::Interrupt { .. }
        ) {
            self.check_interactive_allowed(address, DiscoveryScope::All)?;
        }
        match action {
            TuiAction::SendText {
                text,
                policy,
                wait_timeout_ms,
            } => {
                self.verify_optimistic_guard(address, policy.expected_guard())?;
                let (force, only_if) = policy.to_herdr_params();
                let mut params = serde_json::Map::from_iter([
                    ("terminal".into(), json!(address)),
                    ("text".into(), json!(text)),
                    ("force".into(), json!(force)),
                ]);
                if let Some(cond) = only_if {
                    params.insert("if".into(), json!(cond));
                }
                let rpc_limit = match wait_timeout_ms {
                    Some(ms) => {
                        let dur = Duration::from_millis(*ms);
                        params.insert("wait".into(), json!(true));
                        params.insert("timeout".into(), json!(dur.as_secs_f64()));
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
                let mut params = serde_json::Map::from_iter([("terminal".into(), json!(address))]);
                let rpc_limit = match timeout_ms {
                    Some(ms) => {
                        let dur = Duration::from_millis(*ms);
                        params.insert("timeout".into(), json!(dur.as_secs_f64()));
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
            TuiAction::RespondRequest { .. } => Err(GlobalHerdrError::invalid(
                "respond_request is only supported on remote T3 Code threads",
            )),
        }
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

    /// Sends `keys` to `address` in a single `terminal.keys` RPC after verifying `expected_guard`.
    pub fn send_keys_guarded(
        &self,
        address: &str,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        TerminalAddress::parse(address)
            .map_err(|msg| TerminalError(format!("invalid terminal address {address}: {msg}")))?;
        self.check_interactive_allowed(address, DiscoveryScope::All)
            .map_err(TerminalError::from)?;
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
            let immediate = match parse_live_state(&info)? {
                TerminalLiveState::Exited { cause } => Some(WaitReason::Exit { cause }),
                TerminalLiveState::Live { .. }
                    if cur_turn > prev_turn && cur_status.as_deref() != Some("working") =>
                {
                    Some(WaitReason::Status {})
                }
                TerminalLiveState::Live { .. } => None,
            };
            if let Some(reason) = immediate {
                return Ok(WaitOutcome {
                    terminal: resolved,
                    reason,
                    status: cur_status,
                    turn: cur_turn,
                });
            }
        }
        let mut params = serde_json::Map::from_iter([
            ("terminal".into(), json!(address)),
            ("timeout".into(), json!(timeout.as_secs_f64())),
        ]);
        if let Some(needle) = output_contains {
            params.insert("output".into(), json!(needle));
        }
        let result = self.call_rpc(
            "terminal.wait",
            &Value::Object(params),
            timeout.saturating_add(WAIT_BUFFER),
        )?;
        let wire_ended = result["ended"].as_bool().ok_or_else(|| {
            GlobalHerdrError::internal(format!("terminal.wait missing boolean ended: {result}"))
        })?;
        let reason = WaitReason::from_herdr(
            result["reason"].as_str().unwrap_or("unknown"),
            wire_ended,
            result["exit_code"]
                .as_i64()
                .and_then(|v| i32::try_from(v).ok()),
            result["signal"]
                .as_i64()
                .and_then(|v| i32::try_from(v).ok()),
            result["from"].as_str().map(str::to_string),
        )
        .map_err(GlobalHerdrError::internal)?;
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
        let attach_params = json!({
            "terminal": address,
            "observe": true,
            "history": 0,
            "cols": cols,
            "rows": rows,
        });
        let Some(mut stream) = open_framed_attach(
            &self.socket,
            &attach_params,
            deadline,
            "herdr-core terminal.attach",
            GlobalErrorKind::Internal,
        )?
        else {
            return Ok(None);
        };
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
        rpc_call_raw(&self.socket, method, params, limit)
    }
}

pub(crate) fn rpc_call_raw(
    socket: &Path,
    method: &str,
    params: &Value,
    limit: Duration,
) -> Result<Value, RpcFailure> {
    let deadline = Instant::now() + limit;
    let ctx = format!("herdr-core {method}");
    let mut stream = connect_unix_deadline(socket, deadline).map_err(|err| {
        let global_err =
            GlobalHerdrError::unavailable(format!("{ctx} connect {}: {err}", socket.display()));
        if crate::terminal_support::no_listener(&err) {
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
    write_all_deadline(&mut stream, line.as_bytes(), deadline, &ctx).map_err(RpcFailure::Other)?;
    let answer = read_rpc_line_deadline(&stream, deadline, &ctx).map_err(RpcFailure::Other)?;
    if answer.is_empty() {
        return Err(RpcFailure::EmptyReply(GlobalHerdrError::unavailable(
            format!("{ctx}: socket closed without reply"),
        )));
    }
    let parsed: Value = serde_json::from_str(&answer).map_err(|err| {
        RpcFailure::Other(GlobalHerdrError::internal(format!(
            "{ctx} invalid JSON: {err}"
        )))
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

/// One validated frame delivered on a [`HerdrAttachStream`]'s negotiated channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HerdrAttachFrame {
    /// Terminal output bytes (`WIRE_DATA`).
    Data(Vec<u8>),
    /// The terminal's real grid size (`WIRE_RESIZE`, `u16le` columns then rows).
    Resize {
        /// Terminal columns.
        cols: u16,
        /// Terminal rows.
        rows: u16,
    },
    /// The channel ended (`WIRE_CLOSE`) with optional reason bytes.
    Close(Vec<u8>),
}

/// Streaming non-blocking `terminal.attach` handle (passive observe or interactive).
#[derive(Debug)]
pub struct HerdrAttachStream {
    stream: UnixStream,
    channel: u32,
    mode: HerdrAttachMode,
    inbound: Vec<u8>,
    eof: bool,
    outbound: Vec<u8>,
    out_sent: usize,
    close_state: HerdrCloseState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HerdrAttachMode {
    Observe,
    Interactive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HerdrCloseState {
    Open,
    CloseQueued,
}

impl HerdrAttachStream {
    /// Open the framed hello + passive `observe: true` attach handshake against `socket`.
    pub fn open(
        socket: &Path,
        address: &str,
        cols: u16,
        rows: u16,
    ) -> Result<Self, GlobalHerdrError> {
        Self::open_with_mode(socket, address, cols, rows, false)
    }

    /// Open the attach handshake with explicit passive (`false`) or interactive (`true`) mode.
    pub fn open_with_mode(
        socket: &Path,
        address: &str,
        cols: u16,
        rows: u16,
        interactive: bool,
    ) -> Result<Self, GlobalHerdrError> {
        let deadline = Instant::now() + CALL_LIMIT;
        let ctx = "herdr-core terminal.attach stream";
        let attach_params = json!({
            "terminal": address,
            "observe": !interactive,
            "history": 0,
            "cols": cols,
            "rows": rows,
            "resize_notifications": !interactive,
        });
        let Some(mut stream) = open_framed_attach(
            socket,
            &attach_params,
            deadline,
            ctx,
            GlobalErrorKind::Unavailable,
        )?
        else {
            return Err(GlobalHerdrError::unavailable(
                "herdr-core refused the framed hello (result.framed != true)",
            ));
        };
        let channel = read_attach_channel_reply(&mut stream, deadline, ctx)?;
        stream
            .set_nonblocking(true)
            .map_err(|err| GlobalHerdrError::internal(format!("{ctx}: set nonblocking: {err}")))?;
        Ok(Self {
            stream,
            channel,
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

    /// Whether a clean EOF has been observed on the socket.
    #[must_use]
    pub fn eof(&self) -> bool {
        self.eof
    }

    /// Queue a CREDIT frame granting `bytes` more bytes of terminal output. Zero is a no-op.
    pub fn queue_credit(&mut self, bytes: u32) -> Result<(), GlobalHerdrError> {
        if bytes != 0 {
            self.queue_frame(WIRE_CREDIT, &bytes.to_le_bytes())?;
        }
        Ok(())
    }

    /// Queue a CLOSE frame detaching this observer. Idempotent.
    pub fn queue_close(&mut self) -> Result<(), GlobalHerdrError> {
        if self.close_state != HerdrCloseState::CloseQueued {
            self.queue_frame(WIRE_CLOSE, &[])?;
            self.close_state = HerdrCloseState::CloseQueued;
        }
        Ok(())
    }

    /// Queue raw browser stdin bytes as `WIRE_DATA` (no-op on passive observe streams).
    pub fn queue_input(&mut self, data: &[u8]) -> Result<(), GlobalHerdrError> {
        if self.mode == HerdrAttachMode::Interactive && !data.is_empty() {
            self.queue_frame(WIRE_DATA, data)?;
        }
        Ok(())
    }

    /// Queue a PTY grid resize as `WIRE_RESIZE` (no-op on passive observe streams).
    pub fn queue_resize(&mut self, cols: u16, rows: u16) -> Result<(), GlobalHerdrError> {
        if self.mode != HerdrAttachMode::Interactive {
            return Ok(());
        }
        let mut payload = [0_u8; 4];
        payload[0..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..4].copy_from_slice(&rows.to_le_bytes());
        self.queue_frame(WIRE_RESIZE, &payload)
    }

    /// Whether encoded outbound frames are still waiting to be written.
    #[must_use]
    pub fn outbound_pending(&self) -> bool {
        self.out_sent < self.outbound.len()
    }

    /// Write as much of the queued outbound frames as the socket accepts.
    pub fn flush_outbound(&mut self) -> Result<bool, GlobalHerdrError> {
        while self.out_sent < self.outbound.len() {
            match self.stream.write(&self.outbound[self.out_sent..]) {
                Ok(0) => {
                    return Err(GlobalHerdrError::unavailable(
                        "herdr attach outbound write returned 0 bytes",
                    ));
                }
                Ok(n) => self.out_sent += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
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

    fn compact_outbound(&mut self) {
        if self.out_sent == 0 {
            return;
        }
        if self.out_sent >= self.outbound.len() {
            self.outbound.clear();
            self.out_sent = 0;
        } else if self.out_sent >= OUTBOUND_COMPACT_THRESHOLD
            && self.out_sent * 2 >= self.outbound.len()
        {
            self.outbound.drain(..self.out_sent);
            self.out_sent = 0;
        }
    }

    /// Return the next complete frame addressed to this channel.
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
                        return Err(GlobalHerdrError::internal(format!(
                            "herdr attach stream ended with a truncated frame ({} buffered byte(s))",
                            self.inbound.len()
                        )));
                    }
                    return Ok(None);
                }
                Ok(n) => self.inbound.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(err) => return Err(classify_io_error(&err, "herdr attach read")),
            }
        }
    }

    fn queue_frame(&mut self, kind: u8, payload: &[u8]) -> Result<(), GlobalHerdrError> {
        self.compact_outbound();
        let len = u32::try_from(payload.len()).map_err(|_| {
            GlobalHerdrError::internal("herdr attach outbound payload exceeds u32 length")
        })?;
        let pending = self.outbound.len().saturating_sub(self.out_sent);
        let frame_len = WIRE_HEADER_LEN.saturating_add(payload.len());
        if pending.saturating_add(frame_len) > MAX_ATTACH_OUTBOUND_QUEUE {
            return Err(GlobalHerdrError::internal(format!(
                "herdr attach outbound queue exceeded {MAX_ATTACH_OUTBOUND_QUEUE} bytes"
            )));
        }
        self.outbound
            .extend_from_slice(&encode_wire_header(self.channel, kind, len));
        self.outbound.extend_from_slice(payload);
        Ok(())
    }

    fn decode_buffered(&mut self) -> Result<Option<HerdrAttachFrame>, GlobalHerdrError> {
        loop {
            if self.inbound.len() < WIRE_HEADER_LEN {
                return Ok(None);
            }
            let (channel, kind, len) = decode_wire_header(
                &self.inbound[..WIRE_HEADER_LEN],
                "herdr attach frame payload",
            )?;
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
                        return Err(GlobalHerdrError::internal(format!(
                            "herdr attach RESIZE payload must be 4 bytes, got {}",
                            payload.len()
                        )));
                    }
                    HerdrAttachFrame::Resize {
                        cols: u16::from_le_bytes([payload[0], payload[1]]),
                        rows: u16::from_le_bytes([payload[2], payload[3]]),
                    }
                }
                WIRE_CLOSE => HerdrAttachFrame::Close(payload),
                WIRE_CREDIT => {
                    return Err(GlobalHerdrError::internal(
                        "herdr-core sent CREDIT to an observer; credit flows viewer to core",
                    ));
                }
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

fn write_all_until(stream: &mut UnixStream, bytes: &[u8], deadline: Instant) -> bool {
    let mut written = 0;
    while written < bytes.len() {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        if rem.is_zero() || stream.set_write_timeout(Some(rem)).is_err() {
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
        if tail_ok && self.close_state != HerdrCloseState::CloseQueued {
            self.close_state = HerdrCloseState::CloseQueued;
            let frame = encode_wire_header(self.channel, WIRE_CLOSE, 0);
            let _ = write_all_until(&mut self.stream, &frame, deadline);
        }
    }
}

fn encode_wire_header(channel: u32, kind: u8, len: u32) -> [u8; WIRE_HEADER_LEN] {
    let mut hdr = [0_u8; WIRE_HEADER_LEN];
    hdr[0..4].copy_from_slice(&channel.to_le_bytes());
    hdr[4] = kind;
    hdr[5..9].copy_from_slice(&len.to_le_bytes());
    hdr
}

fn decode_wire_header(hdr: &[u8], label: &str) -> Result<(u32, u8, usize), GlobalHerdrError> {
    let channel = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let kind = hdr[4];
    let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if len > MAX_WIRE_PAYLOAD {
        return Err(GlobalHerdrError::internal(format!(
            "{label} {len} exceeds {MAX_WIRE_PAYLOAD}"
        )));
    }
    Ok((channel, kind, len))
}

fn open_framed_attach(
    socket: &Path,
    attach_params: &Value,
    deadline: Instant,
    ctx: &str,
    empty_hello_kind: GlobalErrorKind,
) -> Result<Option<UnixStream>, GlobalHerdrError> {
    let mut stream = connect_unix_deadline(socket, deadline).map_err(|err| {
        GlobalHerdrError::unavailable(format!("{ctx} connect {}: {err}", socket.display()))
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
            empty_hello_kind,
            "herdr-core hello closed socket without reply",
        ));
    }
    let hello_resp: Value = serde_json::from_str(&hello_line).map_err(|err| {
        GlobalHerdrError::internal(format!(
            "herdr-core hello invalid JSON: {}",
            bounded_attach_text(&err.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
        ))
    })?;
    if hello_resp.get("error").is_some() || hello_resp["result"]["framed"] != true {
        return Ok(None);
    }
    let attach_req = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "terminal.attach",
        "params": attach_params,
    }))
    .map_err(|err| GlobalHerdrError::internal(format!("encode terminal.attach: {err}")))?;
    write_wire_frame_deadline(&mut stream, 0, WIRE_DATA, &attach_req, deadline, ctx)?;
    Ok(Some(stream))
}

fn parse_attach_channel_reply(
    payload: &[u8],
    ctx: &str,
) -> Result<Result<u32, RpcFailure>, GlobalHerdrError> {
    let reply: Value = serde_json::from_slice(payload).map_err(|err| {
        GlobalHerdrError::internal(format!(
            "{ctx} invalid JSON reply: {}",
            bounded_attach_text(&err.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
        ))
    })?;
    if let Some(error) = reply.get("error") {
        // Keep raw fields so RpcFailure::into_error runs redact->escape->bound once.
        return Ok(Err(RpcFailure::Refused {
            kind: error["data"]["kind"]
                .as_str()
                .unwrap_or("internal")
                .to_owned(),
            message: error["message"].as_str().unwrap_or_default().to_owned(),
        }));
    }
    let ch = reply["result"]["channel"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| {
            GlobalHerdrError::internal(format!(
                "terminal.attach missing channel: {}",
                bounded_attach_text(&reply.to_string(), ATTACH_ERROR_TEXT_MAX_CHARS)
            ))
        })?;
    Ok(Ok(ch))
}

fn read_attach_channel_reply(
    stream: &mut UnixStream,
    deadline: Instant,
    ctx: &str,
) -> Result<u32, GlobalHerdrError> {
    loop {
        let Some((channel, kind, payload)) = read_wire_frame_deadline(stream, deadline)? else {
            return Err(GlobalHerdrError::unavailable(format!(
                "{ctx}: socket closed before attach reply"
            )));
        };
        if channel == 0 && kind == WIRE_DATA {
            return parse_attach_channel_reply(&payload, ctx)?
                .map_err(|refusal| refusal.into_error("terminal.attach"));
        }
    }
}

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

/// Bounded non-blocking `AF_UNIX` connect: retries Linux `EAGAIN` backlog saturation until
/// `deadline`, while returning `ECONNREFUSED` immediately for Darwin/BSD and stale sockets.
fn connect_unix_deadline(socket: &Path, deadline: Instant) -> std::io::Result<UnixStream> {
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
        #[allow(clippy::match_same_arms)]
        match connect(&fd, &addr) {
            Ok(()) => break,
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::INPROGRESS) => {
                let mut poll_rem = remaining;
                loop {
                    if poll_rem.is_zero() {
                        return Err(timed_out());
                    }
                    let timeout = Timespec::try_from(poll_rem).unwrap_or(Timespec {
                        tv_sec: i64::MAX,
                        tv_nsec: 999_999_999,
                    });
                    let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                    match poll(&mut fds, Some(&timeout)) {
                        Ok(0) => return Err(timed_out()),
                        Ok(_) => break,
                        Err(rustix::io::Errno::INTR) => {
                            poll_rem = deadline.saturating_duration_since(Instant::now());
                        }
                        Err(err) => return Err(std::io::Error::from(err)),
                    }
                }
                match socket_error(&fd) {
                    Ok(Ok(())) => break,
                    Ok(Err(err)) | Err(err) => return Err(std::io::Error::from(err)),
                }
            }
            Err(rustix::io::Errno::AGAIN) => {
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            // Darwin/BSD XNU returns ECONNREFUSED on both stale sockets and full backlogs: never retry.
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
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            GlobalHerdrError::unavailable(format!("{context}: total socket deadline exceeded"))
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
                return Err(GlobalHerdrError::unavailable(format!(
                    "{context}: socket write returned 0 bytes"
                )));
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
                .filter(|d| !d.is_zero())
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
            return Err(GlobalHerdrError::internal(format!(
                "{context}: RPC response exceeded {MAX_WIRE_PAYLOAD} bytes"
            )));
        }
        out.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if nl.is_some() {
            break;
        }
    }
    String::from_utf8(out)
        .map_err(|err| GlobalHerdrError::internal(format!("{context}: non-UTF8 reply: {err}")))
}

fn read_attach_first_paint(
    stream: &mut UnixStream,
    deadline: Instant,
) -> Result<Option<String>, GlobalHerdrError> {
    let ctx = "herdr-core terminal.attach";
    let mut target_channel = None;
    let mut paint_bytes = Vec::new();
    while let Some((channel, kind, payload)) = read_wire_frame_deadline(stream, deadline)? {
        if channel == 0 && kind == WIRE_DATA {
            match parse_attach_channel_reply(&payload, ctx)? {
                Ok(ch) => target_channel = Some(ch),
                Err(RpcFailure::Refused { ref kind, .. })
                    if matches!(kind.as_str(), "finished" | "not_found" | "needs_framed") =>
                {
                    return Ok(None);
                }
                Err(refusal) => return Err(refusal.into_error("terminal.attach")),
            }
            continue;
        }
        if target_channel == Some(channel) {
            if kind == WIRE_DATA {
                let start = paint_bytes.len();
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
                // Only the bytes appended since the last frame (plus the 7-byte overlap a marker
                // may straddle) need scanning, keeping this linear in total paint bytes.
                if paint_bytes.len() >= MAX_PAINT_BYTES
                    || contains_paint_marker(&paint_bytes[start.saturating_sub(7)..])
                {
                    return Ok(Some(String::from_utf8_lossy(&paint_bytes).into_owned()));
                }
            } else if kind == WIRE_CLOSE {
                break;
            }
        }
    }
    Ok((!paint_bytes.is_empty()).then(|| String::from_utf8_lossy(&paint_bytes).into_owned()))
}

fn contains_paint_marker(bytes: &[u8]) -> bool {
    bytes
        .windows(8)
        .any(|w| w.starts_with(b"\x1b[?9001") && matches!(w[7], b'h' | b'l'))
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
                return Err(GlobalHerdrError::unavailable(format!(
                    "{context}: unexpected EOF reading hello"
                )));
            }
            Ok((n, _)) => n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(errno) => return Err(classify_io_error(&std::io::Error::from(errno), context)),
        };
        let nl = peek[..peeked].iter().position(|&b| b == b'\n');
        let to_consume = nl.map_or(peeked, |idx| idx + 1);
        let exceeds = if nl.is_some() {
            buf.len() + to_consume > MAX_HELLO_LINE_BYTES
        } else {
            buf.len() + to_consume >= MAX_HELLO_LINE_BYTES
        };
        if exceeds {
            return Err(GlobalHerdrError::internal(
                "herdr-core hello line exceeded limit",
            ));
        }
        let start = buf.len();
        buf.resize(start + to_consume, 0);
        DeadlineReader { stream, deadline }
            .read_exact(&mut buf[start..])
            .map_err(|err| classify_io_error(&err, context))?;
        if nl.is_some() {
            break;
        }
    }
    String::from_utf8(buf).map_err(|err| {
        GlobalHerdrError::internal(format!("{context}: hello line invalid UTF-8: {err}"))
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
    let len = u32::try_from(payload.len())
        .map_err(|_| GlobalHerdrError::invalid(format!("{context}: frame too large")))?;
    let header = encode_wire_header(channel, kind, len);
    let (mut head_done, mut body_done) = (0usize, 0usize);
    while head_done < header.len() || body_done < payload.len() {
        let rem = remaining_until(deadline, context)?;
        stream
            .set_write_timeout(Some(rem))
            .map_err(|err| classify_io_error(&err, context))?;
        let head = &header[head_done..];
        let body = &payload[body_done..];
        let written = match stream.write_vectored(&[IoSlice::new(head), IoSlice::new(body)]) {
            Ok(0) => {
                return Err(GlobalHerdrError::unavailable(format!(
                    "{context}: socket write returned 0 bytes"
                )));
            }
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(classify_io_error(&err, context)),
        };
        if written < head.len() {
            head_done += written;
        } else {
            head_done = header.len();
            body_done += (written - head.len()).min(body.len());
        }
    }
    Ok(())
}

fn read_exact_or_eof_start(
    reader: &mut DeadlineReader<'_>,
    buf: &mut [u8],
    context: &str,
) -> Result<bool, GlobalHerdrError> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => {
                return Err(GlobalHerdrError::unavailable(format!(
                    "{context}: unexpected EOF"
                )));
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
    let (channel, kind, len) = decode_wire_header(&header, "herdr-core framed payload")?;
    let mut payload = vec![0_u8; len];
    if !read_exact_or_eof_start(&mut reader, &mut payload, "herdr-core read framed payload")?
        && !payload.is_empty()
    {
        return Err(GlobalHerdrError::unavailable(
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
    let cause = ExitCause::from_herdr(
        item["exit_code"]
            .as_i64()
            .and_then(|v| i32::try_from(v).ok()),
        item["signal"].as_i64().and_then(|v| i32::try_from(v).ok()),
        item["reason"].as_str().map(str::to_string),
    )
    .map_err(GlobalHerdrError::internal)?;
    Ok(TerminalLiveState::Exited { cause })
}

fn is_holder_socket(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let mut parts = stem.rsplit('.');
    match (parts.next(), parts.next()) {
        (Some(last), Some(prefix)) if !prefix.is_empty() && last.eq_ignore_ascii_case("holder") => {
            true
        }
        (Some(id), Some(prev)) => {
            !id.is_empty()
                && parts.next().is_some_and(|p| !p.is_empty())
                && prev.eq_ignore_ascii_case("holder")
        }
        _ => false,
    }
}

fn empty_telemetry(discovery_status: SessionDiscoveryStatus) -> TerminalTelemetrySummary {
    TerminalTelemetrySummary {
        process_count: 0,
        child_count: 0,
        total_rss_kib: 0,
        active_command: None,
        discovery_status,
        session_bytes: None,
        session_mtime_ms: None,
    }
}

fn build_terminal_telemetry_in(
    procs: &ProcSnapshot,
    is_live: bool,
    is_local: bool,
    pid: Option<u32>,
    engine_hint: Option<&AgentEngine>,
) -> (Option<SessionAttachment>, Option<TerminalTelemetrySummary>) {
    if !is_live {
        return (
            None,
            Some(empty_telemetry(SessionDiscoveryStatus::NoLivePid {})),
        );
    }
    if !is_local {
        return (
            None,
            Some(empty_telemetry(
                SessionDiscoveryStatus::RemoteTerminalUnscanned {},
            )),
        );
    }
    let proc_tree = pid.and_then(|p| inspect_process_tree_in(procs, p));
    let (session, discovery_status, session_bytes, session_mtime_ms) = pid
        .map(|p| discover_session_cached_in(procs, p, engine_hint, &[], true))
        .map_or(
            (None, SessionDiscoveryStatus::NoLivePid {}, None, None),
            |o| (o.attachment, o.status, o.file_bytes, o.file_mtime_ms),
        );
    (
        session,
        Some(TerminalTelemetrySummary {
            process_count: proc_tree.as_ref().map_or(0, |t| t.process_count),
            child_count: proc_tree.as_ref().map_or(0, |t| t.child_count),
            total_rss_kib: proc_tree.as_ref().map_or(0, |t| t.total_rss_kib),
            active_command: proc_tree.and_then(|t| t.active_leaf_command),
            discovery_status,
            session_bytes,
            session_mtime_ms,
        }),
    )
}

fn collect_session_events_in(
    procs: &ProcSnapshot,
    is_live: bool,
    is_local: bool,
    pid: Option<u32>,
    engine_hint: Option<&AgentEngine>,
    addr: &str,
) -> (
    Option<SessionAttachment>,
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
    let screen_event = |rule: String, kind: FusedEventKind| FusedAgentEvent {
        canonical_key: CanonicalEventKey::ScreenSignal { digest, rule }.canonical_string(),
        timestamp_ms: None,
        fidelity: EventFidelity::ScreenOnly,
        origins: BTreeSet::from([EventOrigin::HerdrPty]),
        kind,
        session_id: None,
        terminal_address: addr.clone(),
    };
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
        events.push(screen_event(
            format!("state:{status_label}"),
            FusedEventKind::ProcessState {
                status: status_label.to_string(),
                rule: snap.rule().map(str::to_string),
            },
        ));
    }
    if snap.agent_status() == AgentStatus::Blocked {
        let rule = snap.rule().unwrap_or("blocked").to_string();
        events.push(screen_event(
            rule.clone(),
            FusedEventKind::PromptBlocked {
                rule,
                choices_count: snap.choices().len(),
            },
        ));
    }
    events
}

fn osc_fallback_reading(osc: &OscStatus) -> AgentReading {
    let status = AgentStatus::from_herdr(&osc.state);
    let clean = |raw: &str| {
        let sanitized = spawn_core::tui::sanitize_title(raw);
        (!sanitized.is_empty()).then_some(sanitized)
    };
    AgentReading {
        agent: clean(&osc.app),
        status,
        rule: osc.kind.as_deref().and_then(clean),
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

/// Derives a [`SnapshotObservation`] for a remote node terminal snapshot without local `/proc`.
pub fn resolve_remote_snapshot_observation(
    plain_text: &str,
    osc_status: Option<&Value>,
    fallback_agent: Option<&str>,
    fallback_status: AgentStatus,
) -> SnapshotObservation {
    let osc = osc_status.and_then(OscStatus::from_json);
    let reading = resolve_reading_in(&ProcSnapshot::default(), None, plain_text, osc.as_ref());
    SnapshotObservation {
        agent: reading
            .agent
            .or_else(|| fallback_agent.filter(|s| !s.is_empty()).map(str::to_string)),
        agent_status: if reading.status == AgentStatus::Unknown {
            fallback_status
        } else {
            reading.status
        },
        rule: reading.rule,
        blocker_visible: reading.blocker_visible,
    }
}

fn split_machine(address: &str) -> Option<String> {
    address.split_once('/').map(|(m, _)| m.to_string())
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
