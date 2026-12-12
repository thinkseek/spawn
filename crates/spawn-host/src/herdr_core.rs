//! Embedded `herdr-core` adapter (`SPAWN_TERMINAL_BACKEND=herdr`, default engine `spawn-hc`).
//!
//! Communicates with an out-of-process, detached `spawn-hc` (`herdr-core`) daemon
//! over its session Unix domain socket using JSON-RPC 2.0 while running agent
//! detection outside any sandbox via [`crate::herdr_witness`].
//!
//! Because `spawn-hc serve` and `spawn-hc hold` run in their own session/service
//! independently of `spawn-loop`, killing or restarting `spawn-loop` leaves live
//! Agent PTYs and screens intact.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::{
    AgentReading, AgentStatus, KeyGuard, KeySendError, Launch, Runner, ServerSeen, TerminalError,
    TerminalHost, TerminalServer,
};
use spawn_core::tui::{KeyChordSequence, TuiSnapshot};

use crate::herdr_global::HerdrGlobalClient;
use crate::herdr_witness;
use crate::process::ProcessId;
use crate::terminal_support::{
    HANGUP_WAIT, KILL_WAIT, TerminalHostEnv, launch_script, no_listener, peer_server, private,
    remove_scrubbed_env, valid_session,
};

/// Default Herdr session name used when `SPAWN_HERDR_SESSION` is unset.
pub const DEFAULT_SESSION: &str = "spawn";

/// Maximum number of embedded `herdr-core` shards managed by [`HerdrPool`].
pub const MAX_SHARDS: usize = 64;

/// OpenRPC / wire generation expected from `spawn-hc`.
pub const EXPECTED_GENERATION: u32 = 1;

/// Fixed 8-character holder socket discriminator (`<session>.holder.<id>.sock` in `herdr-core`).
const HOLDER_ID: usize = 8;

/// Linux `sockaddr_un::sun_path` max path length excluding trailing NUL.
const MAX_SOCKET_PATH: usize = 107;

const CALL_LIMIT: Duration = Duration::from_secs(10);
const CAPTURE_LIMIT: Duration = Duration::from_secs(15);
const SEND_LIMIT: Duration = Duration::from_secs(20);
const SERVER_START_LIMIT: Duration = Duration::from_secs(20);
const LAUNCH_CLEAR_LIMIT: Duration = Duration::from_secs(2);
const LAUNCH_CLEAR_POLL: Duration = Duration::from_millis(15);
const RECONNECT_BASE: Duration = Duration::from_millis(50);
const RECONNECT_MAX: Duration = Duration::from_secs(2);
const RECONNECT_HEALTHY_WINDOW: Duration = Duration::from_secs(1);

const OWNER_LABEL: &str = "spawn_owner";
const TERMINAL_LABEL: &str = "spawn_terminal";
const WORKSPACE_LABEL: &str = "spawn_workspace";

#[derive(Debug, Clone)]
struct CorePaths {
    state: PathBuf,
    config: PathBuf,
    runtime: PathBuf,
    socket: PathBuf,
    holder_socket: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentSnapshotKey {
    agent: Option<String>,
    status: AgentStatus,
    rule: Option<String>,
    blocker_visible: bool,
}

#[derive(Debug, Clone)]
struct AgentCache {
    key: AgentSnapshotKey,
    seq: u64,
}

#[derive(Debug, Default)]
struct Agents {
    /// `herdr-core` address (`"t1"`) -> Spawn terminal name.
    addresses: HashMap<String, TerminalName>,
    /// Bumped when `addresses` changes.
    generation: u64,
    /// Terminals with pending agent changes to return from `agent_changes()`.
    changed: Vec<TerminalName>,
    /// Last witness reading per terminal, for monotonic `seq` and diff emission.
    last_readings: HashMap<TerminalName, AgentCache>,
    /// Whether the event subscriber thread has been started.
    subscribed: bool,
    /// Server identity already handshaken and swept.
    checked: Option<TerminalServer>,
    /// Set on `HerdrCoreHost::drop` so event subscription shuts down promptly.
    stopped: bool,
    /// Active blocking event-subscription stream shut down on host drop.
    active_stream: Option<std::os::unix::net::UnixStream>,
}

#[derive(Debug, Default)]
struct EventState {
    agents: Mutex<Agents>,
    wake: Condvar,
}

impl Agents {
    fn mark(&mut self, terminal: &TerminalName) {
        if !self.changed.contains(terminal) {
            self.changed.push(terminal.clone());
        }
    }

    fn mark_all(&mut self) {
        let all: Vec<TerminalName> = self.addresses.values().cloned().collect();
        for terminal in &all {
            self.mark(terminal);
        }
    }
}

fn lock(agents: &Mutex<Agents>) -> std::sync::MutexGuard<'_, Agents> {
    agents
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    address: String,
    leader: ProcessId,
    server: TerminalServer,
}

impl Record {
    fn to_text(&self) -> String {
        json!({
            "address": self.address,
            "leader": self.leader.record(),
            "server": self.server,
        })
        .to_string()
    }

    fn pending_text(server: TerminalServer) -> String {
        json!({ "pending": true, "server": server }).to_string()
    }

    fn pending_server(text: &str) -> Option<TerminalServer> {
        let value: Value = serde_json::from_str(text).ok()?;
        (value["pending"] == true)
            .then(|| serde_json::from_value(value["server"].clone()).ok())
            .flatten()
    }

    fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        Some(Self {
            address: value["address"].as_str()?.to_string(),
            leader: ProcessId::parse(value["leader"].as_str()?)?,
            server: serde_json::from_value(value["server"].clone()).ok()?,
        })
    }
}

#[derive(Debug)]
enum Call {
    NoServer,
    Refused { kind: String, message: String },
    Failed(String),
}

impl Call {
    fn into_error(self, what: &str) -> TerminalError {
        match self {
            Self::NoServer => TerminalError(format!("{what}: no herdr-core server is running")),
            Self::Refused { kind, message } => {
                TerminalError(format!("{what}: herdr-core refused ({kind}): {message}"))
            }
            Self::Failed(why) => TerminalError(format!("{what}: {why}")),
        }
    }

    fn gone(&self) -> bool {
        match self {
            Self::NoServer => true,
            Self::Refused { kind, .. } => matches!(kind.as_str(), "not_found" | "finished"),
            Self::Failed(_) => false,
        }
    }
}

struct HerdrCoreConfig {
    program: String,
    session: String,
    waits: (Duration, Duration),
    host_env: TerminalHostEnv,
    beneath: Option<crate::beneath::Beneath>,
}

/// Embedded `herdr-core` terminal host backed by sibling binary `spawn-hc`.
pub struct HerdrCoreHost {
    core: Box<HerdrCoreConfig>,
    events: Arc<EventState>,
}

impl Drop for HerdrCoreHost {
    fn drop(&mut self) {
        let stream = {
            let mut agents = lock(&self.events.agents);
            agents.stopped = true;
            agents.active_stream.take()
        };
        if let Some(stream) = stream {
            let _ = rustix::net::shutdown(&stream, rustix::net::Shutdown::Both);
        }
        self.events.wake.notify_all();
    }
}

impl HerdrCoreHost {
    /// Creates a host talking to `session` through the `spawn-hc` executable at `program`,
    /// configured with explicit process environment [`TerminalHostEnv`].
    pub fn on_session(
        program: &str,
        session: &str,
        host_env: TerminalHostEnv,
    ) -> Result<Self, TerminalError> {
        if !valid_session(session) {
            return Err(TerminalError(format!(
                "{session:?} cannot name Spawn's herdr session: use letters, digits, `_` and `-`, \
                 and not `default` (the user's own session)"
            )));
        }
        let host = Self {
            core: Box::new(HerdrCoreConfig {
                program: program.to_string(),
                session: session.to_string(),
                waits: (HANGUP_WAIT, KILL_WAIT),
                host_env,
                beneath: None,
            }),
            events: Arc::new(EventState::default()),
        };
        // Validate the EFFECTIVE socket paths at construction. `runtime_base`
        // is part of `TerminalHostEnv`, so the short scratch base a caller
        // supplies is already in force here; a deep `HOME` with no short
        // runtime base (or an over-long `runtime_base` itself) fails cleanly
        // instead of aborting later inside the spawned daemon.
        let _ = host.core_paths()?;
        Ok(host)
    }

    /// Reads, restores, and replaces every workspace file below `projects`.
    #[must_use]
    pub fn with_files_beneath(mut self, projects: crate::beneath::Beneath) -> Self {
        self.core.beneath = Some(projects);
        self
    }

    /// Configures terminate hangup/SIGKILL wait durations.
    #[must_use]
    pub fn with_terminate_waits(mut self, hangup: Duration, kill: Duration) -> Self {
        self.core.waits = (hangup, kill);
        self
    }

    /// Herdr session name for this host.
    pub fn session(&self) -> &str {
        &self.core.session
    }

    /// Path/name of the `spawn-hc` executable.
    pub fn program(&self) -> &str {
        &self.core.program
    }

    /// Read-only `hello` and `server.status` facts for `/api/capabilities`.
    /// Never starts a daemon.
    pub fn server_facts(&self) -> Result<Value, TerminalError> {
        let hello = self
            .call(
                "hello",
                &json!({ "generation": EXPECTED_GENERATION, "framed": false }),
                CALL_LIMIT,
            )
            .map_err(|call| call.into_error("hello"))?;
        let status = self
            .call("server.status", &json!({}), CALL_LIMIT)
            .map_err(|call| call.into_error("server.status"))?;
        let pid = status["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok());
        Ok(json!({
            "engine": "herdr-core",
            "generation": hello["generation"],
            "expected_generation": EXPECTED_GENERATION,
            "version": status["version"],
            "build": pid.map_or_else(|| "unknown".to_string(), server_build),
            "pid": status["pid"],
            "uptime_ms": status["uptime_ms"],
            "live": status["live"],
            "finished": status["finished"],
            "holders": status["holders"],
            "witness": "host",
        }))
    }

    fn core_paths(&self) -> Result<CorePaths, TerminalError> {
        // An explicit runtime base must be absolute. An empty `PathBuf`
        // (`PathBuf::new()`) or a relative path would be resolved against the
        // spawned daemon's working directory, so the socket tree could land
        // outside the short, controlled base the caller chose (and a deep
        // relative base could still trip sun_path). Reject both eagerly at
        // construction, for the single host and every pool shard.
        if let Some(base) = &self.core.host_env.runtime_base
            && !base.is_absolute()
        {
            return Err(TerminalError(format!(
                "herdr-core runtime_base must be an absolute path, got {}",
                base.display()
            )));
        }
        let paths = if let Some(base) = &self.core.host_env.runtime_base {
            let state = base.join("hcs").join("herdr-core").join(&self.core.session);
            let config = base.join("hcc").join("herdr-core").join("config.toml");
            let runtime = base.join("hcr");
            let socket = runtime.join(format!("{}.sock", self.core.session));
            let holder_socket = runtime.join(format!("{}.holder.sock", self.core.session));
            CorePaths {
                state,
                config,
                runtime,
                socket,
                holder_socket,
            }
        } else {
            let home = self
                .core
                .host_env
                .home
                .clone()
                .filter(|v| !v.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from("/"));
            let state_home = self
                .core
                .host_env
                .xdg_state_home
                .clone()
                .filter(|v| !v.as_os_str().is_empty())
                .unwrap_or_else(|| home.join(".local/state"));
            let config_home = self
                .core
                .host_env
                .xdg_config_home
                .clone()
                .filter(|v| !v.as_os_str().is_empty())
                .unwrap_or_else(|| home.join(".config"));
            let state = state_home.join("herdr-core").join(&self.core.session);
            let config = config_home.join("herdr-core").join("config.toml");
            let runtime = self
                .core
                .host_env
                .xdg_runtime_dir
                .clone()
                .filter(|v| !v.as_os_str().is_empty())
                .or_else(|| {
                    let run_user = PathBuf::from(format!("/run/user/{}", crate::current_uid()));
                    run_user.is_dir().then_some(run_user)
                })
                .map_or_else(|| state.clone(), |run| run.join("herdr-core"));
            let socket = runtime.join(format!("{}.sock", self.core.session));
            let holder_socket = runtime.join(format!("{}.holder.sock", self.core.session));
            CorePaths {
                state,
                config,
                runtime,
                socket,
                holder_socket,
            }
        };
        let longest_holder = paths.holder_socket.as_os_str().len() + 1 + HOLDER_ID;
        let longest = paths.socket.as_os_str().len().max(longest_holder);
        if longest > MAX_SOCKET_PATH {
            return Err(TerminalError(format!(
                "herdr-core socket path for session {:?} exceeds {MAX_SOCKET_PATH} bytes ({longest} bytes)",
                self.core.session
            )));
        }
        Ok(paths)
    }

    fn state_levels(&self) -> Result<(PathBuf, PathBuf, PathBuf), TerminalError> {
        let base = self
            .core
            .host_env
            .runtime_base
            .clone()
            .or_else(|| {
                self.core
                    .host_env
                    .xdg_runtime_dir
                    .clone()
                    .filter(|v| !v.as_os_str().is_empty())
            })
            .ok_or_else(|| {
                TerminalError(
                    "herdr-core keeps Spawn terminal records in $XDG_RUNTIME_DIR, which is not set"
                        .to_string(),
                )
            })?;
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for word in [self.core.program.as_str(), self.core.session.as_str()] {
            for byte in word.bytes().chain([0]) {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        let user = base.join(format!("spawn-hc-{}", crate::process::current_uid()));
        let directory = user.join(format!("{hash:016x}"));
        Ok((base, user, directory))
    }

    fn state_directory(&self, create: bool) -> Result<PathBuf, TerminalError> {
        let (base, user, directory) = self.state_levels()?;
        private(&base)?;
        for level in [&user, &directory] {
            if create {
                let _ = std::fs::DirBuilder::new().mode(0o700).create(level);
            }
            private(level)?;
        }
        Ok(directory)
    }

    fn state(&self) -> Result<Option<PathBuf>, TerminalError> {
        let (base, user, directory) = self.state_levels()?;
        private(&base)?;
        for level in [&user, &directory] {
            match std::fs::symlink_metadata(level) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    return Err(TerminalError(format!("read {}: {error}", level.display())));
                }
                Ok(_) => private(level)?,
            }
        }
        Ok(Some(directory))
    }

    fn hc_command(&self, arguments: &[&str]) -> Result<Command, TerminalError> {
        let paths = self.core_paths()?;
        let mut command = Command::new(&self.core.program);
        command.args(arguments);
        remove_scrubbed_env(&mut command, &self.core.host_env);
        if let Some(base) = &self.core.host_env.runtime_base {
            command
                .env("XDG_RUNTIME_DIR", &paths.runtime)
                .env("XDG_STATE_HOME", base.join("hcs"))
                .env("XDG_CONFIG_HOME", base.join("hcc"));
        }
        command
            .env("HC_SESSION", &self.core.session)
            .env("HC_SOCKET", &paths.socket);
        Ok(command)
    }

    fn identity(&self) -> ServerSeen {
        let Ok(paths) = self.core_paths() else {
            return ServerSeen::Answers(None);
        };
        match std::os::unix::net::UnixStream::connect(&paths.socket) {
            Ok(stream) => ServerSeen::Answers(peer_server(&stream)),
            Err(error) if no_listener(&error) => ServerSeen::Gone,
            Err(_) => ServerSeen::Answers(None),
        }
    }

    fn ensure_server(&self) -> Result<TerminalServer, TerminalError> {
        match self.identity() {
            ServerSeen::Answers(Some(server)) => return Ok(server),
            ServerSeen::Answers(None) => {
                return Err(TerminalError(format!(
                    "herdr-core session {} answers, but not as a server of this user's",
                    self.core.session
                )));
            }
            ServerSeen::Gone => {}
        }
        let paths = self.core_paths()?;
        for dir in [
            Some(paths.runtime.as_path()),
            Some(paths.state.as_path()),
            paths.config.parent(),
        ]
        .into_iter()
        .flatten()
        {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|error| {
                    TerminalError(format!("create {} for herdr-core: {error}", dir.display()))
                })?;
        }

        let mut command = self.hc_command(&["server", "start"])?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            TerminalError(format!(
                "start {} server start for session {}: {error}",
                self.core.program, self.core.session
            ))
        })?;
        let deadline = Instant::now() + SERVER_START_LIMIT;
        let stderr = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut err_buf = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut pipe, &mut err_buf);
                    }
                    if let ServerSeen::Answers(Some(server)) = self.identity() {
                        return Ok(server);
                    }
                    return Err(TerminalError(format!(
                        "{} server start for session {} exited with {status}: {}",
                        self.core.program,
                        self.core.session,
                        err_buf.trim()
                    )));
                }
                Ok(None) => {
                    if let ServerSeen::Answers(Some(server)) = self.identity() {
                        let _ = child.wait();
                        return Ok(server);
                    }
                    if Instant::now() >= deadline {
                        break "timed out waiting for herdr-core server start";
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(error) => {
                    return Err(TerminalError(format!(
                        "wait for {} server start: {error}",
                        self.core.program
                    )));
                }
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        Err(TerminalError(format!(
            "herdr-core server for session {} did not answer within {} s ({stderr})",
            self.core.session,
            SERVER_START_LIMIT.as_secs()
        )))
    }

    fn call(&self, method: &str, params: &Value, limit: Duration) -> Result<Value, Call> {
        let paths = self.core_paths().map_err(|e| Call::Failed(e.0))?;
        call_at(&paths.socket, method, params, limit)
    }

    fn checked(&self, server: TerminalServer) -> Result<(), TerminalError> {
        if lock(&self.events.agents).checked == Some(server) {
            return Ok(());
        }
        let hello = self
            .call(
                "hello",
                &json!({ "generation": EXPECTED_GENERATION, "framed": false }),
                CALL_LIMIT,
            )
            .map_err(|call| call.into_error("hello"))?;
        let spoken = hello["generation"].as_u64();
        if spoken != Some(u64::from(EXPECTED_GENERATION)) {
            return Err(TerminalError(format!(
                "herdr-core session {} speaks generation {}, and Spawn expects generation {EXPECTED_GENERATION}",
                self.core.session,
                spoken.map_or_else(|| "none".to_string(), |g| g.to_string()),
            )));
        }
        self.sweep(server)?;
        lock(&self.events.agents).checked = Some(server);
        Ok(())
    }

    fn sweep(&self, server: TerminalServer) -> Result<(), TerminalError> {
        let listed = self
            .call(
                "terminal.list",
                &json!({ "all": false, "labels": { OWNER_LABEL: self.core.session } }),
                CALL_LIMIT,
            )
            .map_err(|call| call.into_error("terminal.list"))?;
        let state = self.state()?;
        let ours = |terminal: &TerminalName, address: &str, pid: Option<u32>| {
            state.as_deref().is_some_and(|state| {
                Self::record_in(state, terminal)
                    .ok()
                    .flatten()
                    .is_some_and(|record| {
                        record.address == address
                            && (record.server == server
                                || (record.leader.pid > 1
                                    && pid == Some(record.leader.pid)
                                    && record.leader.alive()))
                    })
                    || Self::pending_in(state, terminal) == Some(server)
            })
        };
        for item in listed["terminals"].as_array().into_iter().flatten() {
            let (Some(address), Some(label)) = (
                item["address"].as_str(),
                item["labels"][TERMINAL_LABEL].as_str(),
            ) else {
                continue;
            };
            let pid = item["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
            let Some(terminal) = label
                .starts_with("spawn-")
                .then(|| TerminalName::new(label).ok())
                .flatten()
            else {
                continue;
            };
            if ours(&terminal, address, pid) {
                continue;
            }
            self.kill_and_remove(address)?;
        }
        Ok(())
    }

    fn kill_and_remove(&self, address: &str) -> Result<(), TerminalError> {
        match self.call("terminal.kill", &json!({ "terminal": address }), CALL_LIMIT) {
            Ok(_) => {}
            Err(call) if call.gone() => {}
            Err(call) => return Err(call.into_error("terminal.kill")),
        }
        let _ = self.call("terminal.rm", &json!({ "terminal": address }), CALL_LIMIT);
        Ok(())
    }

    fn record_path(state: &Path, terminal: &TerminalName) -> PathBuf {
        state.join("terminals").join(terminal.as_str())
    }

    fn staged_path(state: &Path, terminal: &TerminalName) -> PathBuf {
        state.join("staged").join(terminal.as_str())
    }

    fn record(&self, terminal: &TerminalName) -> Result<Option<Record>, TerminalError> {
        match self.state()? {
            None => Ok(None),
            Some(state) => Self::record_in(&state, terminal),
        }
    }

    fn record_in(state: &Path, terminal: &TerminalName) -> Result<Option<Record>, TerminalError> {
        let path = Self::record_path(state, terminal);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Record::parse(&text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(TerminalError(format!("read {}: {error}", path.display()))),
        }
    }

    fn pending_in(state: &Path, terminal: &TerminalName) -> Option<TerminalServer> {
        std::fs::read_to_string(Self::record_path(state, terminal))
            .ok()
            .and_then(|text| Record::pending_server(&text))
    }

    fn close_labelled(&self, terminal: &TerminalName) -> Result<(), TerminalError> {
        let listed = match self.call(
            "terminal.list",
            &json!({
                "all": false,
                "labels": {
                    OWNER_LABEL: self.core.session,
                    TERMINAL_LABEL: terminal.as_str(),
                }
            }),
            CALL_LIMIT,
        ) {
            Ok(listed) => listed,
            Err(call) if call.gone() => return Ok(()),
            Err(call) => return Err(call.into_error("terminal.list")),
        };
        for item in listed["terminals"].as_array().into_iter().flatten() {
            if let Some(address) = item["address"].as_str() {
                self.kill_and_remove(address)?;
            }
        }
        Ok(())
    }

    fn forget(&self, terminal: &TerminalName) {
        if let Ok(state) = self.state_directory(false) {
            let _ = std::fs::remove_file(Self::record_path(&state, terminal));
            let _ = std::fs::remove_file(Self::staged_path(&state, terminal));
        }
    }

    fn live_info(
        &self,
        terminal: &TerminalName,
    ) -> Result<Option<(TerminalServer, Record, Value)>, TerminalError> {
        let Some(record) = self.record(terminal)? else {
            return Ok(None);
        };
        let server = match self.identity() {
            ServerSeen::Gone => return Ok(None),
            ServerSeen::Answers(Some(server)) => server,
            ServerSeen::Answers(None) => {
                return Err(TerminalError(format!(
                    "cannot tell which herdr-core server holds {terminal}"
                )));
            }
        };
        let info = match self.call(
            "terminal.get",
            &json!({ "terminal": record.address }),
            CALL_LIMIT,
        ) {
            Ok(info) => info,
            Err(call) if call.gone() => return Ok(None),
            Err(call) => return Err(call.into_error("terminal.get")),
        };
        let matches_terminal = info["state"].as_str() == Some("live")
            && info["labels"][OWNER_LABEL].as_str() == Some(self.core.session.as_str())
            && info["labels"][TERMINAL_LABEL].as_str() == Some(terminal.as_str())
            && (record.leader.pid <= 1
                || info["pid"].as_u64() == Some(u64::from(record.leader.pid)));
        Ok(matches_terminal.then_some((server, record, info)))
    }

    fn live_record(&self, terminal: &TerminalName) -> Result<Option<Record>, TerminalError> {
        Ok(self.live_info(terminal)?.map(|(_, record, _)| record))
    }

    fn require_live_record(&self, terminal: &TerminalName) -> Result<Record, TerminalError> {
        self.live_record(terminal)?
            .ok_or_else(|| TerminalError(format!("{terminal} does not exist")))
    }

    fn follow(&self, address: &str, terminal: &TerminalName) {
        let start = {
            let mut agents = lock(&self.events.agents);
            if agents.stopped {
                return;
            }
            if agents.addresses.get(address) != Some(terminal) {
                agents
                    .addresses
                    .insert(address.to_string(), terminal.clone());
                agents.generation = agents.generation.wrapping_add(1);
            }
            !std::mem::replace(&mut agents.subscribed, true)
        };
        if !start {
            return;
        }
        let Ok(paths) = self.core_paths() else {
            lock(&self.events.agents).subscribed = false;
            return;
        };
        let session = self.core.session.clone();
        let events = Arc::downgrade(&self.events);
        let spawned = std::thread::Builder::new()
            .name("spawn-hc-events".to_string())
            .spawn(move || subscribe(&paths.socket, &session, &events));
        if spawned.is_err() {
            lock(&self.events.agents).subscribed = false;
        }
    }

    fn unfollow(&self, terminal: &TerminalName) {
        let mut agents = lock(&self.events.agents);
        let addrs: Vec<String> = agents
            .addresses
            .iter()
            .filter(|(_, known)| *known == terminal)
            .map(|(addr, _)| addr.clone())
            .collect();
        for addr in &addrs {
            agents.addresses.remove(addr);
        }
        agents.last_readings.remove(terminal);
        if !addrs.is_empty() {
            agents.generation = agents.generation.wrapping_add(1);
        }
    }

    fn launch_terminal(
        &self,
        state: &Path,
        launch: &Launch,
        server: TerminalServer,
        script: &Path,
    ) -> Result<Record, TerminalError> {
        crate::process::write_private(
            &state.join("terminals"),
            launch.terminal.as_str(),
            &Record::pending_text(server),
        )
        .map_err(|error| TerminalError(format!("record {}: {error}", launch.terminal)))?;

        let started = self
            .call(
                "terminal.run",
                &json!({
                    "argv": ["/bin/sh", script.to_string_lossy()],
                    "cwd": launch.cwd,
                    "size": { "cols": 200, "rows": 120 },
                    "labels": {
                        OWNER_LABEL: self.core.session,
                        TERMINAL_LABEL: launch.terminal.as_str(),
                        WORKSPACE_LABEL: launch.workspace.as_str(),
                    },
                    "no_parent": true,
                    "no_notify": true,
                    "keep": false,
                    "rm": false,
                    "wait": false,
                }),
                CALL_LIMIT,
            )
            .map_err(|call| {
                let _ = std::fs::remove_file(Self::record_path(state, &launch.terminal));
                call.into_error("terminal.run")
            })?;

        let Some(address) = started["address"].as_str().map(str::to_string) else {
            let _ = std::fs::remove_file(Self::record_path(state, &launch.terminal));
            return Err(TerminalError(format!(
                "terminal.run returned no address: {started}"
            )));
        };

        let result = (|| {
            let pid = self.resolve_started_pid(&address, &started)?;
            let record = Record {
                address: address.clone(),
                leader: ProcessId::of(pid),
                server,
            };
            crate::process::write_private(
                &state.join("terminals"),
                launch.terminal.as_str(),
                &record.to_text(),
            )
            .map_err(|error| TerminalError(format!("record {}: {error}", launch.terminal)))?;
            await_script_removed(script);
            Ok(record)
        })();

        if result.is_err() {
            let _ = self.kill_and_remove(&address);
            let _ = std::fs::remove_file(Self::record_path(state, &launch.terminal));
        }
        result
    }

    fn resolve_started_pid(&self, address: &str, initial: &Value) -> Result<u32, TerminalError> {
        if let Some(pid) = initial["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) {
            return Ok(pid);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.call("terminal.get", &json!({ "terminal": address }), CALL_LIMIT) {
                Ok(info) => {
                    if let Some(pid) = info["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) {
                        return Ok(pid);
                    }
                    if info["state"].as_str() == Some("finished") {
                        return Ok(0);
                    }
                }
                Err(call) if call.gone() => return Ok(0),
                Err(call) => return Err(call.into_error("terminal.get")),
            }
            if Instant::now() >= deadline {
                return Err(TerminalError(format!(
                    "herdr-core terminal {address} started without a pid"
                )));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

impl TerminalHost for HerdrCoreHost {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        let state = self.state_directory(true)?;
        if self.live_record(&launch.terminal)?.is_some() {
            return Err(TerminalError(format!("{} already exists", launch.terminal)));
        }
        self.forget(&launch.terminal);
        let server = self.ensure_server()?;
        self.checked(server)?;
        let script = crate::terminal_support::write_private(
            &state,
            &launch.terminal,
            crate::terminal_support::LAUNCH,
            "sh",
            "the launch",
            &launch_script(launch)?,
        )?;
        let launched = self.launch_terminal(&state, launch, server, &script);
        match &launched {
            Ok(record) => {
                self.unfollow(&launch.terminal);
                self.follow(&record.address, &launch.terminal);
            }
            Err(_) => {
                let _ = std::fs::remove_file(&script);
            }
        }
        launched.map(|_| ())
    }

    fn stage_text(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        let state = self.state_directory(true)?;
        if let Some(record) = self.live_record(terminal)?
            && let Ok(info) = self.call(
                "terminal.get",
                &json!({ "terminal": record.address }),
                CALL_LIMIT,
            )
            && info["reason"].as_str() == Some("spawn_pending")
        {
            return Err(TerminalError(format!(
                "herdr-core refused before typing (agent_not_ready): the agent in {terminal} \
                 does not take input yet; nothing was typed"
            )));
        }
        crate::process::write_private(&state.join("staged"), terminal.as_str(), text)
            .map_err(|error| TerminalError(format!("stage the text for {terminal}: {error}")))
    }

    fn submit_staged(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        let state = self.state_directory(false)?;
        let staged = Self::staged_path(&state, terminal);
        let text = std::fs::read_to_string(&staged)
            .map_err(|error| TerminalError(format!("nothing staged for {terminal}: {error}")))?;
        let record = self.require_live_record(terminal)?;
        if text.is_empty() {
            let _ = std::fs::remove_file(&staged);
            return self
                .call(
                    "terminal.keys",
                    &json!({ "terminal": record.address, "keys": ["enter"] }),
                    CALL_LIMIT,
                )
                .map(|_| ())
                .map_err(|call| call.into_error("terminal.keys"));
        }
        match self.call(
            "terminal.send",
            &json!({
                "terminal": record.address,
                "text": text,
                "force": false,
                "wait": false,
            }),
            SEND_LIMIT,
        ) {
            Ok(_) => {
                let _ = std::fs::remove_file(&staged);
                Ok(())
            }
            Err(Call::Refused { ref kind, .. }) if kind == "blocked" => {
                Err(TerminalError(format!(
                    "herdr-core refused before typing (blocked): the agent in {terminal} is \
                     blocked on a dialog; nothing was typed"
                )))
            }
            Err(call) => {
                let _ = std::fs::remove_file(&staged);
                Err(call.into_error("terminal.send"))
            }
        }
    }

    fn send_keys(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        let translated: Vec<String> = keys
            .iter()
            .map(|key| hc_key(key))
            .collect::<Result<Vec<_>, _>>()?;
        let record = self.require_live_record(terminal)?;
        if translated.is_empty() {
            return Ok(());
        }
        self.call(
            "terminal.keys",
            &json!({ "terminal": record.address, "keys": translated }),
            CALL_LIMIT,
        )
        .map_err(|call| call.into_error("terminal.keys"))?;
        Ok(())
    }

    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<Option<TuiSnapshot>, TerminalError> {
        let record = self.require_live_record(terminal)?;
        let paths = self.core_paths()?;
        HerdrGlobalClient::at_socket(&paths.socket)
            .snapshot(&record.address)
            .map(Some)
            .map_err(TerminalError::from)
    }

    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        let record = self.require_live_record(terminal)?;
        let paths = self.core_paths()?;
        HerdrGlobalClient::at_socket(&paths.socket).send_keys_guarded(
            &record.address,
            keys,
            expected_guard,
        )
    }

    fn is_alive(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        Ok(self.live_record(terminal)?.is_some())
    }

    fn server(&self) -> ServerSeen {
        self.identity()
    }

    fn runner(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<Runner, TerminalError> {
        Ok(match self.live_record(terminal)? {
            None => Runner::Gone,
            Some(record) => runner_of(terminal, &record),
        })
    }

    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, Runner)>, TerminalError> {
        let state = self.state()?;
        let gone = || {
            terminals
                .iter()
                .map(|(terminal, _)| (terminal.clone(), Runner::Gone))
                .collect()
        };
        let server = match self.identity() {
            ServerSeen::Gone => return Ok(gone()),
            ServerSeen::Answers(Some(server)) => server,
            ServerSeen::Answers(None) => {
                return Err(TerminalError(
                    "cannot tell which herdr-core server answers".to_string(),
                ));
            }
        };
        let listed = match self.call(
            "terminal.list",
            &json!({ "all": false, "labels": { OWNER_LABEL: self.core.session } }),
            CALL_LIMIT,
        ) {
            Ok(listed) => listed,
            Err(Call::NoServer) => return Ok(gone()),
            Err(call) => return Err(call.into_error("terminal.list")),
        };
        let live: HashMap<&str, (Option<&str>, Option<u32>)> = listed["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["state"].as_str() == Some("live"))
            .filter_map(|t| {
                let addr = t["address"].as_str()?;
                let label = t["labels"][TERMINAL_LABEL].as_str();
                let pid = t["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                Some((addr, (label, pid)))
            })
            .collect();
        let Some(state) = state else {
            return Ok(gone());
        };
        terminals
            .iter()
            .map(|(terminal, _)| {
                let runner = match Self::record_in(&state, terminal)? {
                    Some(record) => match live.get(record.address.as_str()) {
                        Some(&(label, pid))
                            if label == Some(terminal.as_str())
                                && (record.server == server
                                    || (record.leader.pid > 1
                                        && pid == Some(record.leader.pid))) =>
                        {
                            runner_of(terminal, &record)
                        }
                        _ => Runner::Gone,
                    },
                    None => Runner::Gone,
                };
                Ok((terminal.clone(), runner))
            })
            .collect()
    }

    fn capture_tail(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        let record = self.require_live_record(terminal)?;
        let read = self
            .call(
                "terminal.read",
                &json!({ "terminal": record.address, "lines": lines }),
                CAPTURE_LIMIT,
            )
            .map_err(|call| call.into_error("terminal.read"))?;
        read["text"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| TerminalError(format!("terminal.read returned no text: {read}")))
    }

    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        let Some(record) = self.record(terminal)? else {
            if let Some(state) = self.state()?
                && let Some(server) = Self::pending_in(&state, terminal)
            {
                if matches!(self.identity(), ServerSeen::Answers(Some(now)) if now == server) {
                    self.close_labelled(terminal)?;
                }
                self.forget(terminal);
            }
            return Ok(());
        };
        let leaders: Vec<u32> = if record.leader.leads_its_session() {
            vec![record.leader.pid]
        } else {
            Vec::new()
        };
        let mut killed_by_server = false;
        if let ServerSeen::Answers(Some(server)) = self.identity() {
            let owned_by_label = server != record.server
                && self
                    .call(
                        "terminal.get",
                        &json!({ "terminal": record.address }),
                        CALL_LIMIT,
                    )
                    .is_ok_and(|info| {
                        info["labels"][TERMINAL_LABEL].as_str() == Some(terminal.as_str())
                    });
            if server == record.server || owned_by_label {
                self.kill_and_remove(&record.address)?;
                killed_by_server = true;
            }
        }
        if !killed_by_server && !leaders.is_empty() {
            crate::terminal_support::signal_sessions(&leaders, rustix::process::Signal::TERM);
        }
        crate::terminal_support::wait_sessions_gone(
            terminal,
            &leaders,
            self.core.waits,
            "terminal.kill",
        )?;
        crate::terminal_support::end_stragglers(
            workspace.path(),
            self.core.waits,
            self.core.host_env.home.as_deref(),
        )?;
        self.forget(terminal);
        self.unfollow(terminal);
        Ok(())
    }

    fn terminate_waits(&self) -> bool {
        true
    }

    fn agent(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<Option<AgentReading>, TerminalError> {
        let Some((server, record, info)) = self.live_info(terminal)? else {
            return Ok(Some(herdr_witness::no_agent()));
        };
        self.checked(server)?;
        self.follow(&record.address, terminal);
        let pid = info["pid"]
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
            .or((record.leader.pid > 1).then_some(record.leader.pid));
        let osc_status = herdr_witness::OscStatus::from_json(&info["status"]);
        let screen = match self.call(
            "terminal.read",
            &json!({ "terminal": record.address, "lines": spawn_core::screen::TAIL_LINES }),
            CAPTURE_LIMIT,
        ) {
            Ok(read) => read["text"].as_str().unwrap_or_default().to_string(),
            Err(call) if call.gone() => return Ok(Some(herdr_witness::no_agent())),
            Err(call) => return Err(call.into_error("terminal.read")),
        };
        let mut reading = herdr_witness::observe(pid, &screen, osc_status.as_ref());
        let key = AgentSnapshotKey {
            agent: reading.agent.clone(),
            status: reading.status,
            rule: reading.rule.clone(),
            blocker_visible: reading.blocker_visible,
        };
        let mut agents = lock(&self.events.agents);
        let next_seq = match agents.last_readings.get(terminal) {
            Some(prev) if prev.key == key => prev.seq,
            prev => {
                let had_prev = prev.is_some();
                let seq = prev.map_or(u64::from(reading.agent.is_some()), |p| p.seq + 1);
                agents
                    .last_readings
                    .insert(terminal.clone(), AgentCache { key, seq });
                if reading.agent.is_some() || had_prev {
                    agents.mark(terminal);
                }
                seq
            }
        };
        reading.seq = next_seq;
        Ok(Some(reading))
    }

    fn agent_changes(&self) -> Vec<TerminalName> {
        std::mem::take(&mut lock(&self.events.agents).changed)
    }

    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        crate::terminal_support::read_from_files(
            self.core.beneath.as_ref(),
            workspace,
            path,
            offset,
        )
    }

    fn file_length(
        &self,
        workspace: &WorkspaceId,
        path: &str,
    ) -> Result<Option<u64>, TerminalError> {
        crate::terminal_support::file_length_files(self.core.beneath.as_ref(), workspace, path)
    }

    fn list_dirs(&self, _workspace: &WorkspaceId, dir: &str) -> Result<Vec<String>, TerminalError> {
        crate::terminal_support::list_dirs_files(self.core.beneath.as_ref(), dir)
    }

    fn list_dirs_up_to(
        &self,
        _workspace: &WorkspaceId,
        dir: &str,
        limit: usize,
    ) -> Result<Vec<String>, TerminalError> {
        crate::terminal_support::list_dirs_files_up_to(self.core.beneath.as_ref(), dir, limit)
    }

    fn write_new(
        &self,
        _workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        crate::terminal_support::write_new_file(self.core.beneath.as_ref(), path, bytes)
    }

    fn replace_grown(
        &self,
        _workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
        current: &[u8],
    ) -> Result<bool, TerminalError> {
        crate::terminal_support::replace_grown_file(
            self.core.beneath.as_ref(),
            path,
            bytes,
            current,
        )
    }
}

/// Deterministic 64-bit FNV-1a hash used to assign terminals to shards
/// identically across `spawn loop`, `spawn serve`, and restarts.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3_u64);
    }
    hash
}

/// Sharded pool of embedded `spawn-hc` (`herdr-core`) daemons
/// (`<session>-s0`, `<session>-s1`, ...) distributing terminals deterministically
/// by terminal name so high-concurrency fleets avoid saturating a single server.
pub struct HerdrPool {
    shards: Vec<HerdrCoreHost>,
}

impl HerdrPool {
    /// Open a pool of `shards` independent embedded `herdr-core` sessions (`1..=MAX_SHARDS`).
    ///
    /// With `shards == 1`, runs `spawn-hc` on `base_session` directly; with
    /// `shards > 1`, runs on `{base_session}-s0` through `{base_session}-s{shards - 1}`.
    ///
    /// # Errors
    ///
    /// When `shards` is outside `1..=MAX_SHARDS`, or `base_session` cannot name
    /// a `herdr-core` session.
    pub fn on_core_session(
        program: &str,
        base_session: &str,
        shards: usize,
        host_env: &TerminalHostEnv,
    ) -> Result<Self, TerminalError> {
        if !(1..=MAX_SHARDS).contains(&shards) {
            return Err(TerminalError(format!(
                "herdr shard count must be between 1 and {MAX_SHARDS}, not {shards}"
            )));
        }
        let hosts = if shards == 1 {
            vec![HerdrCoreHost::on_session(
                program,
                base_session,
                host_env.clone(),
            )?]
        } else {
            let mut list = Vec::with_capacity(shards);
            for index in 0..shards {
                let session = format!("{base_session}-s{index}");
                list.push(HerdrCoreHost::on_session(
                    program,
                    &session,
                    host_env.clone(),
                )?);
            }
            list
        };
        Ok(Self { shards: hosts })
    }

    /// Pin host-side transcript and project file operations beneath `projects`
    /// (handled on shard 0 because file access is host-local).
    #[must_use]
    pub fn with_files_beneath(mut self, projects: crate::beneath::Beneath) -> Self {
        let mut iter = std::mem::take(&mut self.shards).into_iter();
        if let Some(first) = iter.next() {
            let mut updated = Vec::with_capacity(1 + iter.len());
            updated.push(first.with_files_beneath(projects));
            updated.extend(iter);
            self.shards = updated;
        }
        self
    }

    /// Number of shards in this pool.
    #[must_use]
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// Whether this pool wraps embedded `herdr-core` shards (`spawn-hc`).
    #[must_use]
    pub const fn is_core(&self) -> bool {
        true
    }

    /// Primary embedded `herdr-core` shard (`s0`).
    #[must_use]
    pub fn primary_core(&self) -> Option<&HerdrCoreHost> {
        self.shards.first()
    }

    /// Session names of every shard in index order.
    #[must_use]
    pub fn shard_sessions(&self) -> Vec<&str> {
        self.shards.iter().map(HerdrCoreHost::session).collect()
    }

    /// Deterministic shard index for `terminal`.
    #[must_use]
    pub fn shard_index(&self, terminal: &TerminalName) -> usize {
        let len = u64::try_from(self.shards.len()).unwrap_or(1).max(1);
        usize::try_from(fnv1a_64(terminal.as_str().as_bytes()) % len).unwrap_or(0)
    }

    fn shard(&self, terminal: &TerminalName) -> &HerdrCoreHost {
        &self.shards[self.shard_index(terminal)]
    }
}

impl TerminalHost for HerdrPool {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        self.shard(&launch.terminal).start(launch)
    }

    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.shard(terminal).stage_text(terminal, workspace, text)
    }

    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.shard(terminal).submit_staged(terminal, workspace)
    }

    fn submit_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.shard(terminal).submit_text(terminal, workspace, text)
    }

    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.shard(terminal).send_keys(terminal, workspace, keys)
    }

    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<TuiSnapshot>, TerminalError> {
        self.shard(terminal).capture_snapshot(terminal, workspace)
    }

    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &KeyChordSequence,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        self.shard(terminal)
            .send_key_chords(terminal, workspace, keys, expected_guard)
    }

    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.shard(terminal).is_alive(terminal, workspace)
    }

    fn server(&self) -> ServerSeen {
        if self.shards.len() == 1 {
            return self.shards[0].server();
        }
        if self
            .shards
            .iter()
            .any(|shard| !matches!(shard.server(), ServerSeen::Gone))
        {
            ServerSeen::Answers(None)
        } else {
            ServerSeen::Gone
        }
    }

    fn runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Runner, TerminalError> {
        self.shard(terminal).runner(terminal, workspace)
    }

    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, Runner)>, TerminalError> {
        if terminals.is_empty() {
            return Ok(Vec::new());
        }
        if self.shards.len() == 1 {
            return self.shards[0].runners(terminals);
        }
        let mut buckets: Vec<Vec<(usize, TerminalName, WorkspaceId)>> =
            vec![Vec::new(); self.shards.len()];
        for (orig_idx, (terminal, workspace)) in terminals.iter().enumerate() {
            let shard_idx = self.shard_index(terminal);
            buckets[shard_idx].push((orig_idx, terminal.clone(), workspace.clone()));
        }
        let mut collected: Vec<(usize, TerminalName, Runner)> = Vec::with_capacity(terminals.len());
        std::thread::scope(|scope| -> Result<(), TerminalError> {
            let mut handles = Vec::new();
            for (shard_idx, items) in buckets.into_iter().enumerate() {
                if items.is_empty() {
                    continue;
                }
                let shard = &self.shards[shard_idx];
                handles.push(scope.spawn(move || {
                    let query: Vec<(TerminalName, WorkspaceId)> = items
                        .iter()
                        .map(|(_, terminal, workspace)| (terminal.clone(), workspace.clone()))
                        .collect();
                    let results = shard.runners(&query)?;
                    let mapped: Vec<(usize, TerminalName, Runner)> = items
                        .into_iter()
                        .zip(results)
                        .map(|((orig_idx, _, _), (terminal, runner))| (orig_idx, terminal, runner))
                        .collect();
                    Ok::<_, TerminalError>(mapped)
                }));
            }
            for handle in handles {
                let part = handle.join().map_err(|_| {
                    TerminalError("herdr pool runners thread panicked".to_string())
                })??;
                collected.extend(part);
            }
            Ok(())
        })?;
        collected.sort_by_key(|(orig_idx, _, _)| *orig_idx);
        Ok(collected
            .into_iter()
            .map(|(_, terminal, runner)| (terminal, runner))
            .collect())
    }

    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        self.shard(terminal)
            .capture_tail(terminal, workspace, lines)
    }

    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.shard(terminal).terminate(terminal, workspace)
    }

    fn terminate_waits(&self) -> bool {
        true
    }

    fn agent(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<AgentReading>, TerminalError> {
        self.shard(terminal).agent(terminal, workspace)
    }

    fn agent_changes(&self) -> Vec<TerminalName> {
        let mut changed = Vec::new();
        for shard in &self.shards {
            changed.extend(shard.agent_changes());
        }
        changed
    }

    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        self.shards[0].read_from(workspace, path, offset)
    }

    fn file_length(
        &self,
        workspace: &WorkspaceId,
        path: &str,
    ) -> Result<Option<u64>, TerminalError> {
        self.shards[0].file_length(workspace, path)
    }

    fn list_dirs(&self, workspace: &WorkspaceId, dir: &str) -> Result<Vec<String>, TerminalError> {
        self.shards[0].list_dirs(workspace, dir)
    }

    fn list_dirs_up_to(
        &self,
        workspace: &WorkspaceId,
        dir: &str,
        limit: usize,
    ) -> Result<Vec<String>, TerminalError> {
        self.shards[0].list_dirs_up_to(workspace, dir, limit)
    }

    fn write_new(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        self.shards[0].write_new(workspace, path, bytes)
    }

    fn replace_grown(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
        current: &[u8],
    ) -> Result<bool, TerminalError> {
        self.shards[0].replace_grown(workspace, path, bytes, current)
    }
}

fn runner_of(terminal: &TerminalName, record: &Record) -> Runner {
    if record.leader.alive() {
        Runner::Running
    } else {
        Runner::Untracked(format!(
            "the terminal {} of {terminal} no longer runs the runner Spawn started there \
             (pid {} is gone)",
            record.address, record.leader.pid
        ))
    }
}

fn await_script_removed(script: &Path) {
    let deadline = Instant::now() + LAUNCH_CLEAR_LIMIT;
    while script.exists() && Instant::now() < deadline {
        std::thread::sleep(LAUNCH_CLEAR_POLL);
    }
}

/// Translates a Spawn key name into a `herdr-core` `terminal.keys` key name.
fn hc_key(key: &str) -> Result<String, TerminalError> {
    let named = match key {
        "Enter" | "KPEnter" => Some("enter"),
        "Escape" => Some("esc"),
        "Tab" => Some("tab"),
        "BTab" => Some("shift+tab"),
        "BSpace" => Some("backspace"),
        "Space" | " " => Some("space"),
        "DC" => Some("delete"),
        "IC" => Some("insert"),
        "Home" => Some("home"),
        "End" => Some("end"),
        "PPage" => Some("pageup"),
        "NPage" => Some("pagedown"),
        "Up" => Some("up"),
        "Down" => Some("down"),
        "Left" => Some("left"),
        "Right" => Some("right"),
        _ => None,
    };
    if let Some(named) = named {
        return Ok(named.to_string());
    }
    let unknown = || TerminalError(format!("herdr-core has no key for the tmux key {key:?}"));
    if let Some(rest) = key.strip_prefix('F')
        && let Ok(number) = rest.parse::<u8>()
        && (1..=12).contains(&number)
    {
        return Ok(format!("f{number}"));
    }
    for (prefix, modifier) in [("C-", "ctrl"), ("M-", "alt")] {
        if let Some(rest) = key.strip_prefix(prefix) {
            let base = hc_modified_target(rest).ok_or_else(unknown)?;
            return Ok(format!("{modifier}+{base}"));
        }
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch.is_ascii_uppercase() => {
            Ok(format!("shift+{}", ch.to_ascii_lowercase()))
        }
        (Some(ch), None) if is_hc_literal_key(ch) => Ok(ch.to_string()),
        _ => Err(unknown()),
    }
}

fn hc_modified_target(target: &str) -> Option<String> {
    if target == "\\" || target == "backslash" {
        return Some("backslash".to_string());
    }
    let mut chars = target.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if is_hc_literal_key(ch) || ch.is_ascii_uppercase() => {
            Some(ch.to_ascii_lowercase().to_string())
        }
        _ => None,
    }
}

fn is_hc_literal_key(ch: char) -> bool {
    ch.is_ascii_lowercase()
        || ch.is_ascii_digit()
        || matches!(
            ch,
            '`' | '\\' | '[' | ']' | ',' | '=' | '-' | '.' | '\'' | ';' | '/'
        )
}

fn call_at(socket: &Path, method: &str, params: &Value, limit: Duration) -> Result<Value, Call> {
    let stream = match std::os::unix::net::UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(error) if no_listener(&error) => return Err(Call::NoServer),
        Err(error) => {
            return Err(Call::Failed(format!(
                "connect to {}: {error}",
                socket.display()
            )));
        }
    };
    let failed = |error: std::io::Error| Call::Failed(format!("herdr-core {method}: {error}"));
    stream.set_read_timeout(Some(limit)).map_err(failed)?;
    stream.set_write_timeout(Some(limit)).map_err(failed)?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let mut line = request.to_string();
    line.push('\n');
    (&stream).write_all(line.as_bytes()).map_err(failed)?;
    let mut answer = String::new();
    std::io::BufReader::new(&stream)
        .read_line(&mut answer)
        .map_err(failed)?;
    if answer.is_empty() {
        return Err(Call::NoServer);
    }
    let parsed: Value = serde_json::from_str(&answer)
        .map_err(|error| Call::Failed(format!("herdr-core {method} invalid JSON: {error}")))?;
    if let Some(error) = parsed.get("error") {
        let kind = error["data"]["kind"]
            .as_str()
            .unwrap_or("internal")
            .to_string();
        let message = error["message"].as_str().unwrap_or_default().to_string();
        return Err(Call::Refused { kind, message });
    }
    Ok(parsed["result"].clone())
}

fn wait_reconnect(shared: &EventState, backoff: &mut Duration) -> bool {
    let guard = lock(&shared.agents);
    let (guard, _) = shared
        .wake
        .wait_timeout_while(guard, *backoff, |agents| !agents.stopped)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let stopped = guard.stopped;
    *backoff = (*backoff * 2).min(RECONNECT_MAX);
    !stopped
}

fn open_event_stream(
    socket: &Path,
    session: &str,
) -> Option<(
    std::io::BufReader<std::os::unix::net::UnixStream>,
    std::os::unix::net::UnixStream,
)> {
    let stream = std::os::unix::net::UnixStream::connect(socket).ok()?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "events.subscribe",
        "params": { "labels": { OWNER_LABEL: session } },
    });
    let mut req_line = request.to_string();
    req_line.push('\n');
    if stream.set_read_timeout(Some(CALL_LIMIT)).is_err()
        || stream.set_write_timeout(Some(CALL_LIMIT)).is_err()
        || (&stream).write_all(req_line.as_bytes()).is_err()
    {
        return None;
    }
    let mut reader = std::io::BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).is_err() || first.is_empty() {
        return None;
    }
    if reader.get_ref().set_read_timeout(None).is_err() {
        return None;
    }
    let shutdown_handle = reader.get_ref().try_clone().ok()?;
    Some((reader, shutdown_handle))
}

fn subscribe(socket: &Path, session: &str, events: &Weak<EventState>) {
    let mut reconnected = false;
    let mut backoff = RECONNECT_BASE;
    loop {
        let Some(shared) = events.upgrade() else {
            return;
        };
        if lock(&shared.agents).stopped {
            return;
        }
        drop(shared);

        let Some((mut reader, shutdown_handle)) = open_event_stream(socket, session) else {
            reconnected = true;
            let Some(shared) = events.upgrade() else {
                return;
            };
            if !wait_reconnect(&shared, &mut backoff) {
                return;
            }
            continue;
        };
        {
            let Some(shared) = events.upgrade() else {
                return;
            };
            let mut agents = lock(&shared.agents);
            if agents.stopped {
                return;
            }
            agents.active_stream = Some(shutdown_handle);
            if std::mem::take(&mut reconnected) {
                agents.mark_all();
            }
        }
        let connected_at = Instant::now();
        let mut saw_event = false;
        let mut line = String::new();
        loop {
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line.ends_with('\n') => {
                    let Some(shared) = events.upgrade() else {
                        return;
                    };
                    if handle_event_line(&mut lock(&shared.agents), &line) {
                        saw_event = true;
                        backoff = RECONNECT_BASE;
                    }
                    line.clear();
                }
                Ok(_) => {}
            }
        }
        reconnected = true;
        if saw_event || connected_at.elapsed() >= RECONNECT_HEALTHY_WINDOW {
            backoff = RECONNECT_BASE;
        }
        let Some(shared) = events.upgrade() else {
            return;
        };
        lock(&shared.agents).active_stream = None;
        if !wait_reconnect(&shared, &mut backoff) {
            return;
        }
    }
}

fn handle_event_line(agents: &mut Agents, line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    let method = value["method"].as_str().unwrap_or_default();
    if method == "missed" {
        agents.mark_all();
        return true;
    }
    if method != "event" {
        return false;
    }
    let Some(address) = value["params"]["terminal"].as_str() else {
        return false;
    };
    if let Some(terminal) = agents.addresses.get(address).cloned() {
        agents.mark(&terminal);
    }
    true
}

/// The build identifier of the executable the serving process at `pid` runs.
///
/// Read from `/proc/<pid>/exe`, never from the `program` path on disk: a deploy
/// replaces that path while an older server keeps running the old inode, so
/// both can report the same `hc` version from different builds. The identifier
/// is the linker's GNU build-id, read the way `herdr-core` reads its own
/// (`elf:<hex>`), and `unknown` when the running binary has none or the
/// process cannot be read (another user, a non-Linux host).
#[cfg(target_os = "linux")]
fn server_build(pid: u32) -> String {
    use std::io::Read as _;
    let mut head = Vec::new();
    std::fs::File::open(format!("/proc/{pid}/exe"))
        .and_then(|file| file.take(64 << 10).read_to_end(&mut head))
        .ok()
        .and_then(|_| elf_build_id(&head))
        .map_or_else(|| "unknown".to_string(), |id| format!("elf:{id}"))
}

#[cfg(not(target_os = "linux"))]
fn server_build(_: u32) -> String {
    "unknown".to_string()
}

/// The GNU build-id note of a 64-bit little-endian ELF, from its first bytes.
/// `None` for anything else, including a binary whose linker stamped no id.
#[cfg(target_os = "linux")]
fn elf_build_id(elf: &[u8]) -> Option<String> {
    let int = |at: usize, len: usize| {
        let bytes = elf.get(at..at.checked_add(len)?)?;
        Some(bytes.iter().rev().fold(0usize, |n, &b| n << 8 | b as usize))
    };
    if elf.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (table, size) = (int(0x20, 8)?, int(0x36, 2)?);
    (0..int(0x38, 2)?).find_map(|i| {
        let header = table.checked_add(i.checked_mul(size)?)?;
        if int(header, 4)? != 4 {
            return None; // not PT_NOTE
        }
        let mut at = int(header + 8, 8)?;
        let end = at.checked_add(int(header + 0x20, 8)?)?;
        while at.checked_add(12)? <= end {
            let (name, desc, kind) = (int(at, 4)?, int(at + 4, 4)?, int(at + 8, 4)?);
            let desc_at = (at + 12).checked_add(name.next_multiple_of(4))?;
            if kind == 3 && elf.get(at + 12..at + 12 + name)? == b"GNU\0" {
                use std::fmt::Write as _;
                let id = elf.get(desc_at..desc_at.checked_add(desc)?)?;
                let mut hex = String::with_capacity(desc * 2);
                for byte in id {
                    let _ = write!(hex, "{byte:02x}");
                }
                return Some(hex);
            }
            at = desc_at.checked_add(desc.next_multiple_of(4))?;
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_running_binary_is_named_by_the_linkers_build_id() {
        let elf = std::fs::read("/proc/self/exe").expect("read /proc/self/exe");
        let id = elf_build_id(&elf).expect("the linker stamps a build id");
        assert_eq!(server_build(std::process::id()), format!("elf:{id}"));
        assert_eq!(elf_build_id(b"#!/bin/sh\n"), None);
    }

    #[test]
    fn an_unreadable_server_binary_is_unknown() {
        assert_eq!(server_build(u32::MAX), "unknown");
    }

    #[test]
    fn key_translation_covers_tmux_specials_modifiers_and_literals() {
        assert_eq!(hc_key("Enter").unwrap(), "enter");
        assert_eq!(hc_key("Escape").unwrap(), "esc");
        assert_eq!(hc_key("BTab").unwrap(), "shift+tab");
        assert_eq!(hc_key("DC").unwrap(), "delete");
        assert_eq!(hc_key("PPage").unwrap(), "pageup");
        assert_eq!(hc_key("NPage").unwrap(), "pagedown");
        assert_eq!(hc_key("F12").unwrap(), "f12");
        assert_eq!(hc_key("C-c").unwrap(), "ctrl+c");
        assert_eq!(hc_key("M-x").unwrap(), "alt+x");
        assert_eq!(hc_key("Y").unwrap(), "shift+y");
        assert_eq!(hc_key("1").unwrap(), "1");
        assert_eq!(hc_key("Space").unwrap(), "space");
        assert!(hc_key("F13").is_err());
        assert!(hc_key("bad-key").is_err());
    }

    #[test]
    fn valid_sessions_and_socket_bounds_are_enforced() {
        let env = crate::TerminalHostEnv {
            runtime_base: Some(PathBuf::from("/tmp/hc")),
            ..crate::TerminalHostEnv::default()
        };
        assert!(HerdrCoreHost::on_session("spawn-hc", "default", env.clone()).is_err());
        assert!(HerdrCoreHost::on_session("spawn-hc", "a/b", env.clone()).is_err());
        let host = HerdrCoreHost::on_session("spawn-hc", "spawn-hc-test", env).unwrap();
        let paths = host.core_paths().unwrap();
        assert!(paths.socket.ends_with("hcr/spawn-hc-test.sock"));
        assert!(paths.state.ends_with("hcs/herdr-core/spawn-hc-test"));
        assert!(paths.config.ends_with("hcc/herdr-core/config.toml"));
    }

    /// Regression for the N252 L1 gate spill (`gate-c4315dd69608-y7rj04cz`):
    /// a deep `HOME` (the gate's per-job home under
    /// `/data01/spawn-node/l1/spawn-node/gate/<job>.<epoch>/h`) with
    /// `XDG_RUNTIME_DIR` unset and a fresh sandbox `/run` made the
    /// `$HOME/.local/state/herdr-core/<session>/<session>.holder.<id>.sock`
    /// path exceed Linux's 107-byte `sun_path`, and `on_session` validated
    /// that HOME-derived path BEFORE callers could redirect the runtime base.
    /// `runtime_base` now travels inside [`TerminalHostEnv`], so the short
    /// base is in force at construction for both a single host and a pool.
    #[test]
    fn runtime_base_in_env_beats_a_deep_home_and_is_validated_eagerly() {
        let long_home = PathBuf::from(
            "/data01/spawn-node/l1/spawn-node/gate/gate-c4315dd69608-y7rj04cz.3/home-xxxxxxxxxxxxxxxx",
        );
        assert!(
            long_home.as_os_str().len() >= 80,
            "the fixture home must stay in the 80+ byte deep-path class"
        );
        let short_base = PathBuf::from("/tmp/hc-uds-fix");
        let env = crate::TerminalHostEnv {
            home: Some(long_home),
            xdg_state_home: None,
            xdg_config_home: None,
            xdg_runtime_dir: None,
            runtime_base: Some(short_base),
            scrubbed_env_keys: Vec::new(),
        };

        let host = HerdrCoreHost::on_session("spawn-hc", "hc-uds-long-home", env.clone())
            .expect("a short runtime_base makes the deep HOME irrelevant");
        let paths = host.core_paths().expect("core paths");
        let longest_holder = paths.holder_socket.as_os_str().len() + 1 + HOLDER_ID;
        assert!(
            longest_holder <= MAX_SOCKET_PATH,
            "short runtime base must keep the holder socket within sun_path: {longest_holder}"
        );

        let pool = HerdrPool::on_core_session("spawn-hc", "hc-uds-pool", 2, &env)
            .expect("the pool constructs every shard with the same effective short paths");
        assert_eq!(pool.shard_count(), 2);

        // An over-long runtime_base is itself rejected at construction, with
        // the 107-byte socket-path error, for the host and for the pool.
        let deep_base = PathBuf::from(format!("/data01/tmp/uds-socket-limit/{}", "d".repeat(72)));
        assert!(
            deep_base.as_os_str().len() > 90,
            "the over-long fixture base must exceed 90 bytes"
        );
        let deep_env = crate::TerminalHostEnv {
            runtime_base: Some(deep_base),
            ..crate::TerminalHostEnv::default()
        };
        let Err(host_err) = HerdrCoreHost::on_session("spawn-hc", "hc", deep_env.clone()) else {
            panic!("an over-long runtime_base must fail at on_session");
        };
        assert!(
            host_err.0.contains("exceeds 107 bytes"),
            "unexpected host error: {}",
            host_err.0
        );
        let Err(pool_err) = HerdrPool::on_core_session("spawn-hc", "hc", 1, &deep_env) else {
            panic!("an over-long runtime_base must fail at on_core_session");
        };
        assert!(
            pool_err.0.contains("exceeds 107 bytes"),
            "unexpected pool error: {}",
            pool_err.0
        );

        // An empty base (`PathBuf::new()`) and a relative base are rejected
        // eagerly as non-absolute, at BOTH construction entry points: the
        // single host's `on_session` and the pool's `on_core_session` (which
        // builds every shard through `on_session`).
        for bad_base in [PathBuf::new(), PathBuf::from("relative/hc")] {
            let bad_env = crate::TerminalHostEnv {
                runtime_base: Some(bad_base.clone()),
                ..crate::TerminalHostEnv::default()
            };
            let Err(host_err) = HerdrCoreHost::on_session("spawn-hc", "hc", bad_env.clone()) else {
                panic!("a non-absolute runtime_base {bad_base:?} must fail at on_session");
            };
            assert!(
                host_err.0.contains("runtime_base must be an absolute path"),
                "unexpected host error for {bad_base:?}: {}",
                host_err.0
            );
            let Err(pool_err) = HerdrPool::on_core_session("spawn-hc", "hc", 1, &bad_env) else {
                panic!("a non-absolute runtime_base {bad_base:?} must fail at on_core_session");
            };
            assert!(
                pool_err.0.contains("runtime_base must be an absolute path"),
                "unexpected pool error for {bad_base:?}: {}",
                pool_err.0
            );
        }
    }

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mock_base(tag: &str) -> TempDirGuard {
        use std::os::unix::fs::PermissionsExt;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = Path::new("/tmp").join(format!("shc-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hcr")).expect("create mock hcr");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("base 0700");
        std::fs::set_permissions(dir.join("hcr"), std::fs::Permissions::from_mode(0o700))
            .expect("hcr 0700");
        TempDirGuard(dir)
    }

    fn write_mock_frame(
        stream: &mut std::os::unix::net::UnixStream,
        channel: u32,
        kind: u8,
        payload: &[u8],
    ) {
        let mut header = [0_u8; 9];
        header[0..4].copy_from_slice(&channel.to_le_bytes());
        header[4] = kind;
        let len = u32::try_from(payload.len()).expect("frame len");
        header[5..9].copy_from_slice(&len.to_le_bytes());
        stream.write_all(&header).expect("write frame hdr");
        stream.write_all(payload).expect("write frame body");
    }

    fn read_mock_frame(stream: &mut std::os::unix::net::UnixStream) {
        let mut header = [0_u8; 9];
        std::io::Read::read_exact(stream, &mut header).expect("read frame hdr");
        let len = usize::try_from(u32::from_le_bytes([
            header[5], header[6], header[7], header[8],
        ]))
        .expect("usize");
        let mut body = vec![0_u8; len];
        std::io::Read::read_exact(stream, &mut body).expect("read frame body");
    }

    #[derive(Clone)]
    struct MockServerSpec {
        owner: String,
        terminal_label: String,
        paint_vt: Arc<Mutex<String>>,
        sent_keys: Arc<Mutex<Vec<Vec<String>>>>,
    }

    fn spawn_owner_mock_server(sock: &Path, spec: MockServerSpec) -> std::thread::JoinHandle<()> {
        let listener = std::os::unix::net::UnixListener::bind(sock).expect("bind owner mock");
        std::thread::spawn(move || {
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
                let req: Value = serde_json::from_str(&line).expect("jsonrpc req");
                let method = req["method"].as_str().unwrap_or_default();
                if method == "__stop" {
                    let _ = stream.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n");
                    break;
                }
                if method == "hello" && req["params"]["framed"] == true {
                    let hello = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "generation": 1, "framed": true }
                    });
                    stream
                        .write_all(format!("{hello}\n").as_bytes())
                        .expect("write framed hello");
                    read_mock_frame(&mut stream);
                    let attach = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": { "channel": 1 }
                    }))
                    .expect("attach json");
                    let paint = spec.paint_vt.lock().expect("paint lock").clone();
                    write_mock_frame(&mut stream, 0, 0, &attach);
                    write_mock_frame(&mut stream, 1, 0, paint.as_bytes());
                    write_mock_frame(&mut stream, 1, 2, &[]);
                    continue;
                }
                let result = handle_mock_rpc(method, &req["params"], &spec);
                let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                stream
                    .write_all(format!("{resp}\n").as_bytes())
                    .expect("write rpc");
            }
        })
    }

    fn handle_mock_rpc(method: &str, params: &Value, spec: &MockServerSpec) -> Value {
        match method {
            "hello" => json!({ "generation": 1, "framed": false }),
            "terminal.get" => json!({
                "address": params["terminal"],
                "labels": {
                    OWNER_LABEL: spec.owner,
                    TERMINAL_LABEL: spec.terminal_label,
                },
                "state": "live",
                "pid": std::process::id(),
                "cols": 120,
                "rows": 40,
            }),
            "terminal.keys" => {
                let keys: Vec<String> = params["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                spec.sent_keys.lock().expect("keys log").push(keys);
                json!({ "ok": true })
            }
            other => panic!("unexpected mock method {other}"),
        }
    }

    fn register_record(host: &HerdrCoreHost, terminal: &TerminalName, address: &str) {
        let state = host.state_directory(true).expect("state dir");
        let term_dir = state.join("terminals");
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&term_dir);
        let paths = host.core_paths().expect("core paths");
        let stream = std::os::unix::net::UnixStream::connect(&paths.socket).expect("connect mock");
        let server = peer_server(&stream).expect("peer server");
        let rec = Record {
            address: address.to_string(),
            leader: ProcessId::of(std::process::id()),
            server,
        };
        crate::process::write_private(&term_dir, terminal.as_str(), &rec.to_text())
            .expect("write record");
    }

    #[test]
    fn two_owners_sharing_spawn_exec_name_never_cross_read_or_collide() {
        let base = mock_base("owners");
        let env_a = crate::TerminalHostEnv {
            runtime_base: Some(base.0.clone()),
            ..crate::TerminalHostEnv::default()
        };
        let env_b = crate::TerminalHostEnv {
            runtime_base: Some(base.0.clone()),
            ..crate::TerminalHostEnv::default()
        };
        let host_a = HerdrCoreHost::on_session("spawn-hc", "owner-a", env_a).expect("host a");
        let host_b = HerdrCoreHost::on_session("spawn-hc", "owner-b", env_b).expect("host b");

        let spec_a = MockServerSpec {
            owner: "owner-a".to_string(),
            terminal_label: "spawn-exec_1".to_string(),
            paint_vt: Arc::new(Mutex::new(
                "\x1b[H\x1b[2JOwner A Screen\r\n  \x1b[0;7m1. Allow A\x1b[0m\r\n\x1b[2;3H\x1b[?9001l".to_string(),
            )),
            sent_keys: Arc::new(Mutex::new(Vec::new())),
        };
        let spec_b = MockServerSpec {
            owner: "owner-b".to_string(),
            terminal_label: "spawn-exec_1".to_string(),
            paint_vt: Arc::new(Mutex::new(
                "\x1b[H\x1b[2JOwner B Screen\r\n  \x1b[0;7m1. Allow B\x1b[0m\r\n\x1b[2;3H\x1b[?9001l".to_string(),
            )),
            sent_keys: Arc::new(Mutex::new(Vec::new())),
        };

        let sock_a = host_a.core_paths().expect("paths a").socket;
        let sock_b = host_b.core_paths().expect("paths b").socket;
        let srv_a = spawn_owner_mock_server(&sock_a, spec_a);
        let srv_b = spawn_owner_mock_server(&sock_b, spec_b);

        let term = TerminalName::new("spawn-exec_1").expect("terminal");
        let ws = WorkspaceId::new("local:/tmp").expect("ws");
        register_record(&host_a, &term, "t1");
        register_record(&host_b, &term, "t1");

        let local_a = crate::LocalTerminalHost::HerdrCore(host_a);
        let local_b = crate::LocalTerminalHost::HerdrCore(host_b);
        let snap_a = local_a
            .capture_snapshot(&term, &ws)
            .expect("cap a")
            .expect("some a");
        let snap_b = local_b
            .capture_snapshot(&term, &ws)
            .expect("cap b")
            .expect("some b");
        assert!(snap_a.plain_text().contains("Owner A Screen"));
        assert!(!snap_a.plain_text().contains("Owner B Screen"));
        assert!(snap_b.plain_text().contains("Owner B Screen"));

        let _ = call_at(&sock_a, "__stop", &json!({}), CALL_LIMIT);
        let _ = call_at(&sock_b, "__stop", &json!({}), CALL_LIMIT);
        srv_a.join().expect("join a");
        srv_b.join().expect("join b");
    }

    #[test]
    fn mismatched_owner_label_refuses_and_send_key_chords_enforces_cas() {
        let base = mock_base("cas");
        let env = crate::TerminalHostEnv {
            runtime_base: Some(base.0.clone()),
            ..crate::TerminalHostEnv::default()
        };
        let host = HerdrCoreHost::on_session("spawn-hc", "owner-a", env).expect("host");
        let sock = host.core_paths().expect("paths").socket;
        let paint_vt = Arc::new(Mutex::new(
            "\x1b[H\x1b[2JSelect?\r\n  \x1b[0;7m1. Allow\x1b[0m\r\n  2. Deny\r\n\x1b[2;3H\x1b[?9001l".to_string(),
        ));
        let sent_keys = Arc::new(Mutex::new(Vec::new()));
        let spec = MockServerSpec {
            owner: "owner-b".to_string(),
            terminal_label: "spawn-exec_1".to_string(),
            paint_vt: Arc::clone(&paint_vt),
            sent_keys: Arc::clone(&sent_keys),
        };
        let srv = spawn_owner_mock_server(&sock, spec);
        let term = TerminalName::new("spawn-exec_1").expect("terminal");
        let ws = WorkspaceId::new("local:/tmp").expect("ws");
        register_record(&host, &term, "t1");

        // Foreign spawn_owner label must be rejected cleanly by live_info.
        let foreign_err = host
            .capture_snapshot(&term, &ws)
            .expect_err("foreign owner must fail");
        assert!(foreign_err.0.contains("does not exist"), "{foreign_err}");

        // Matching owner delivers single batch with CAS guard, then aborts on highlight shift.
        let _ = call_at(&sock, "__stop", &json!({}), CALL_LIMIT);
        srv.join().expect("join first");
        let spec2 = MockServerSpec {
            owner: "owner-a".to_string(),
            terminal_label: "spawn-exec_1".to_string(),
            paint_vt: Arc::clone(&paint_vt),
            sent_keys: Arc::clone(&sent_keys),
        };
        let _ = std::fs::remove_file(&sock);
        let srv2 = spawn_owner_mock_server(&sock, spec2);
        let local = crate::LocalTerminalHost::HerdrCore(host);
        let snap1 = local
            .capture_snapshot(&term, &ws)
            .expect("cap")
            .expect("some");
        let chords = KeyChordSequence::from_legacy_keys(&["Down", "Enter"]).expect("chords");
        local
            .send_key_chords(
                &term,
                &ws,
                &chords,
                Some(KeyGuard::FullScreen(snap1.guard())),
            )
            .expect("matching full-screen guard sends single batch");
        assert_eq!(
            sent_keys.lock().expect("keys").as_slice(),
            &[vec!["down".to_string(), "enter".to_string()]]
        );

        // Dialog guard tolerates external spinner ticks while still rejecting highlight shifts.
        *paint_vt.lock().expect("spinner") =
            "\x1b[H\x1b[2J⠋ Working (00:01)\r\n────────────────────\r\nSelect?\r\n  \x1b[0;7m1. Allow\x1b[0m\r\n  2. Deny\r\n────────────────────\r\n\x1b[1;3H\x1b[?9001l".to_string();
        let dialog_base = local
            .capture_snapshot(&term, &ws)
            .expect("cap dialog")
            .expect("some dialog");
        let dialog_token = KeyGuard::Dialog(dialog_base.dialog_guard().expect("dialog guard"));
        *paint_vt.lock().expect("spinner tick") =
            "\x1b[H\x1b[2J⠹ Working (00:08)\r\n────────────────────\r\nSelect?\r\n  \x1b[0;7m1. Allow\x1b[0m\r\n  2. Deny\r\n────────────────────\r\n\x1b[1;12H\x1b[?9001l".to_string();
        local
            .send_key_chords(&term, &ws, &chords, Some(dialog_token))
            .expect("dialog guard tolerates external spinner/timer/cursor churn");
        assert_eq!(sent_keys.lock().expect("keys").len(), 2);

        *paint_vt.lock().expect("shift") =
            "\x1b[H\x1b[2J⠹ Working (00:08)\r\n────────────────────\r\nSelect?\r\n  1. Allow\r\n  \x1b[0;7m2. Deny\x1b[0m\r\n────────────────────\r\n\x1b[4;3H\x1b[?9001l".to_string();
        let cas_err = local
            .send_key_chords(&term, &ws, &chords, Some(dialog_token))
            .expect_err("highlight shift must fail closed");
        assert!(
            matches!(cas_err, KeySendError::GuardMismatch { .. }),
            "expected typed GuardMismatch, got {cas_err:?}"
        );
        assert_eq!(sent_keys.lock().expect("keys").len(), 2);

        // Legacy `send_keys` also sends a single batch with zero inter-key pause.
        local
            .send_keys(&term, &ws, &["Down", "Enter"])
            .expect("single-batch send_keys");
        assert_eq!(
            sent_keys.lock().expect("keys").as_slice(),
            &[
                vec!["down".to_string(), "enter".to_string()],
                vec!["down".to_string(), "enter".to_string()],
                vec!["down".to_string(), "enter".to_string()],
            ]
        );

        let _ = call_at(&sock, "__stop", &json!({}), CALL_LIMIT);
        srv2.join().expect("join second");
    }

    #[test]
    fn only_a_plain_session_of_spawn_s_own_is_taken() {
        let env = crate::TerminalHostEnv::default();
        for good in ["spawn", "spawn-test_1", "S2"] {
            assert!(
                HerdrCoreHost::on_session("spawn-hc", good, env.clone()).is_ok(),
                "{good}"
            );
        }
        for bad in ["", "default", "a b", "../x", "x/y", &"x".repeat(65)] {
            assert!(
                HerdrCoreHost::on_session("spawn-hc", bad, env.clone()).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn herdr_pool_core_shards_deterministically_and_validates_bounds() {
        use super::{HerdrPool, MAX_SHARDS};
        let env = crate::TerminalHostEnv::default();
        assert!(HerdrPool::on_core_session("spawn-hc", "hc-test", 0, &env).is_err());
        assert!(HerdrPool::on_core_session("spawn-hc", "hc-test", MAX_SHARDS + 1, &env).is_err());

        let single =
            HerdrPool::on_core_session("spawn-hc", "hc-test", 1, &env).expect("single shard");
        assert!(single.is_core());
        assert_eq!(single.shard_count(), 1);
        assert_eq!(single.shard_sessions(), vec!["hc-test"]);
        assert!(single.primary_core().is_some());

        let pool = HerdrPool::on_core_session("spawn-hc", "hc-test", 4, &env).expect("4 shards");
        assert!(pool.is_core());
        assert_eq!(pool.shard_count(), 4);
        assert_eq!(
            pool.shard_sessions(),
            vec!["hc-test-s0", "hc-test-s1", "hc-test-s2", "hc-test-s3"]
        );

        let mut counts = [0usize; 4];
        for i in 0..32 {
            let term = TerminalName::new(format!("spawn-core-{i:04}")).expect("terminal");
            let idx = pool.shard_index(&term);
            assert_eq!(idx, pool.shard_index(&term));
            counts[idx] += 1;
        }
        assert!(
            counts.iter().all(|&c| c > 0),
            "all core shards should be hit: {counts:?}"
        );
    }

    #[test]
    fn subscribe_backs_off_when_server_closes_immediately_after_handshake() {
        let base = mock_base("sub-backoff");
        let sock = base.0.join("hcr/sub.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind listener");

        let server = std::thread::spawn(move || {
            let mut accepts = Vec::with_capacity(3);
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept subscribe");
                accepts.push(Instant::now());
                let mut reader =
                    std::io::BufReader::new(stream.try_clone().expect("clone server stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read subscribe req");
                stream
                    .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n")
                    .expect("write subscribe ack");
                stream.flush().expect("flush subscribe ack");
                drop(reader);
                drop(stream);
            }
            drop(listener);
            accepts
        });

        let state = Arc::new(EventState::default());
        let weak = Arc::downgrade(&state);
        let sub_sock = sock.clone();
        let subscriber = std::thread::spawn(move || subscribe(&sub_sock, "spawn-test", &weak));

        let accepts = server.join().expect("server join");
        assert_eq!(accepts.len(), 3);
        let gap_1_2 = accepts[1].duration_since(accepts[0]);
        let gap_2_3 = accepts[2].duration_since(accepts[1]);
        assert!(
            gap_2_3 >= Duration::from_millis(80),
            "expected exponential backoff (>= 80ms) after immediate EOF, got gap_1_2={gap_1_2:?} gap_2_3={gap_2_3:?}"
        );

        let stream = {
            let mut agents = lock(&state.agents);
            agents.stopped = true;
            agents.active_stream.take()
        };
        if let Some(stream) = stream {
            let _ = rustix::net::shutdown(&stream, rustix::net::Shutdown::Both);
        }
        state.wake.notify_all();
        subscriber.join().expect("subscriber join");
    }
}
