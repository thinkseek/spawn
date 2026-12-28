//! Embedded `herdr-core` adapter (`SPAWN_TERMINAL_BACKEND=herdr`, default engine `spawn-hc`).

#![forbid(unsafe_code)]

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

use crate::herdr_global::{HerdrGlobalClient, RpcFailure, rpc_call_raw};
use crate::herdr_witness;
use crate::process::ProcessId;
use crate::terminal_support::{
    HANGUP_WAIT, KILL_WAIT, TerminalHostEnv, delegate_terminal_host_file_ops,
    delegate_terminal_host_terminal_ops, launch_script, no_listener, peer_server, private,
    remove_scrubbed_env, valid_session,
};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Default Herdr session name used when `SPAWN_HERDR_SESSION` is unset.
pub const DEFAULT_SESSION: &str = "spawn";
/// Maximum number of embedded `herdr-core` shards managed by [`HerdrPool`].
pub const MAX_SHARDS: usize = 64;
/// OpenRPC / wire generation expected from `spawn-hc`.
pub const EXPECTED_GENERATION: u32 = 1;

const HOLDER_ID: usize = 8;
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
    addresses: HashMap<String, TerminalName>,
    generation: u64,
    changed: Vec<TerminalName>,
    last_readings: HashMap<TerminalName, AgentCache>,
    subscribed: bool,
    checked: Option<TerminalServer>,
    stopped: bool,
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

fn json_pid(value: &Value) -> Option<u32> {
    value["pid"].as_u64().and_then(|p| u32::try_from(p).ok())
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
        matches!(self, Self::NoServer)
            || matches!(
                self,
                Self::Refused { kind, .. } if matches!(kind.as_str(), "not_found" | "finished")
            )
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
    /// Creates a host talking to `session` through `program` with explicit [`TerminalHostEnv`].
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

    /// Read-only `hello` and `server.status` facts for `/api/capabilities`. Never starts a daemon.
    pub fn server_facts(&self) -> Result<Value, TerminalError> {
        let hello = self
            .call(
                "hello",
                &json!({ "generation": EXPECTED_GENERATION, "framed": false }),
                CALL_LIMIT,
            )
            .map_err(|c| c.into_error("hello"))?;
        let status = self
            .call("server.status", &json!({}), CALL_LIMIT)
            .map_err(|c| c.into_error("server.status"))?;
        Ok(json!({
            "engine": "herdr-core",
            "generation": hello["generation"],
            "expected_generation": EXPECTED_GENERATION,
            "version": status["version"],
            "build": json_pid(&status).map_or_else(|| "unknown".to_string(), server_build),
            "pid": status["pid"],
            "uptime_ms": status["uptime_ms"],
            "live": status["live"],
            "finished": status["finished"],
            "holders": status["holders"],
            "witness": "host",
        }))
    }

    fn core_paths(&self) -> Result<CorePaths, TerminalError> {
        let env = &self.core.host_env;
        let non_empty = |opt: &Option<PathBuf>| opt.clone().filter(|v| !v.as_os_str().is_empty());
        let (state, config, runtime) = if let Some(base) = &env.runtime_base {
            if !base.is_absolute() {
                return Err(TerminalError(format!(
                    "herdr-core runtime_base must be an absolute path, got {}",
                    base.display()
                )));
            }
            (
                base.join("hcs").join("herdr-core").join(&self.core.session),
                base.join("hcc").join("herdr-core").join("config.toml"),
                base.join("hcr"),
            )
        } else {
            let home = non_empty(&env.home).unwrap_or_else(|| PathBuf::from("/"));
            let state = non_empty(&env.xdg_state_home)
                .unwrap_or_else(|| home.join(".local/state"))
                .join("herdr-core")
                .join(&self.core.session);
            let config = non_empty(&env.xdg_config_home)
                .unwrap_or_else(|| home.join(".config"))
                .join("herdr-core")
                .join("config.toml");
            let runtime = non_empty(&env.xdg_runtime_dir)
                .or_else(|| {
                    let run_user = PathBuf::from(format!("/run/user/{}", crate::current_uid()));
                    run_user.is_dir().then_some(run_user)
                })
                .map_or_else(|| state.clone(), |run| run.join("herdr-core"));
            (state, config, runtime)
        };
        let socket = runtime.join(format!("{}.sock", self.core.session));
        let holder_socket = runtime.join(format!("{}.holder.sock", self.core.session));
        let longest = socket
            .as_os_str()
            .len()
            .max(holder_socket.as_os_str().len() + 1 + HOLDER_ID);
        if longest > MAX_SOCKET_PATH {
            return Err(TerminalError(format!(
                "herdr-core socket path for session {:?} exceeds {MAX_SOCKET_PATH} bytes ({longest} bytes)",
                self.core.session
            )));
        }
        Ok(CorePaths {
            state,
            config,
            runtime,
            socket,
        })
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
        let mut key = Vec::with_capacity(self.core.program.len() + self.core.session.len() + 2);
        key.extend_from_slice(self.core.program.as_bytes());
        key.push(0);
        key.extend_from_slice(self.core.session.as_bytes());
        key.push(0);
        let hash = fnv1a_64(&key);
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
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(TerminalError(format!("read {}: {err}", level.display()))),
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
            Err(err) if no_listener(&err) => ServerSeen::Gone,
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
                .map_err(|err| {
                    TerminalError(format!("create {} for herdr-core: {err}", dir.display()))
                })?;
        }
        let mut child = self
            .hc_command(&["server", "start"])?
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                TerminalError(format!(
                    "start {} server start for session {}: {err}",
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
                Err(err) => {
                    return Err(TerminalError(format!(
                        "wait for {} server start: {err}",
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
        rpc_call_raw(&paths.socket, method, params, limit).map_err(|err| match err {
            RpcFailure::ConnectUnreachable(_) | RpcFailure::EmptyReply(_) => Call::NoServer,
            RpcFailure::Refused { kind, message } => Call::Refused { kind, message },
            RpcFailure::Other(e) => Call::Failed(e.message),
        })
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
            .map_err(|c| c.into_error("hello"))?;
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
            .map_err(|c| c.into_error("terminal.list"))?;
        let state = self.state()?;
        for item in listed["terminals"].as_array().into_iter().flatten() {
            let (Some(address), Some(label)) = (
                item["address"].as_str(),
                item["labels"][TERMINAL_LABEL].as_str(),
            ) else {
                continue;
            };
            let Some(terminal) = label
                .starts_with("spawn-")
                .then(|| TerminalName::new(label).ok())
                .flatten()
            else {
                continue;
            };
            let pid = json_pid(item);
            let ours = state.as_deref().is_some_and(|st| {
                Self::record_in(st, &terminal)
                    .ok()
                    .flatten()
                    .is_some_and(|r| {
                        r.address == address
                            && (r.server == server
                                || (r.leader.pid > 1
                                    && pid == Some(r.leader.pid)
                                    && r.leader.alive()))
                    })
                    || Self::pending_in(st, &terminal) == Some(server)
            });
            if !ours {
                self.kill_and_remove(address)?;
            }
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
        self.state()?
            .map_or(Ok(None), |st| Self::record_in(&st, terminal))
    }

    fn record_in(state: &Path, terminal: &TerminalName) -> Result<Option<Record>, TerminalError> {
        let path = Self::record_path(state, terminal);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Record::parse(&text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(TerminalError(format!("read {}: {err}", path.display()))),
        }
    }

    fn pending_in(state: &Path, terminal: &TerminalName) -> Option<TerminalServer> {
        std::fs::read_to_string(Self::record_path(state, terminal))
            .ok()
            .and_then(|t| Record::pending_server(&t))
    }

    fn close_labelled(&self, terminal: &TerminalName) -> Result<(), TerminalError> {
        let listed = match self.call(
            "terminal.list",
            &json!({
                "all": false,
                "labels": { OWNER_LABEL: self.core.session, TERMINAL_LABEL: terminal.as_str() }
            }),
            CALL_LIMIT,
        ) {
            Ok(listed) => listed,
            Err(call) if call.gone() => return Ok(()),
            Err(call) => return Err(call.into_error("terminal.list")),
        };
        for addr in listed["terminals"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["address"].as_str())
        {
            self.kill_and_remove(addr)?;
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
        let matches = info["state"].as_str() == Some("live")
            && info["labels"][OWNER_LABEL].as_str() == Some(self.core.session.as_str())
            && info["labels"][TERMINAL_LABEL].as_str() == Some(terminal.as_str())
            && (record.leader.pid <= 1 || json_pid(&info) == Some(record.leader.pid));
        Ok(matches.then_some((server, record, info)))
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
        if std::thread::Builder::new()
            .name("spawn-hc-events".to_string())
            .spawn(move || subscribe(&paths.socket, &session, &events))
            .is_err()
        {
            lock(&self.events.agents).subscribed = false;
        }
    }

    fn unfollow(&self, terminal: &TerminalName) {
        let mut agents = lock(&self.events.agents);
        let before = agents.addresses.len();
        agents.addresses.retain(|_, known| known != terminal);
        agents.last_readings.remove(terminal);
        if agents.addresses.len() != before {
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
        .map_err(|err| TerminalError(format!("record {}: {err}", launch.terminal)))?;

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
            .map_err(|err| TerminalError(format!("record {}: {err}", launch.terminal)))?;
            let deadline = Instant::now() + LAUNCH_CLEAR_LIMIT;
            while script.exists() && Instant::now() < deadline {
                std::thread::sleep(LAUNCH_CLEAR_POLL);
            }
            Ok(record)
        })();
        if result.is_err() {
            let _ = self.kill_and_remove(&address);
            let _ = std::fs::remove_file(Self::record_path(state, &launch.terminal));
        }
        result
    }

    fn resolve_started_pid(&self, address: &str, initial: &Value) -> Result<u32, TerminalError> {
        if let Some(pid) = json_pid(initial) {
            return Ok(pid);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.call("terminal.get", &json!({ "terminal": address }), CALL_LIMIT) {
                Ok(info) => {
                    if let Some(pid) = json_pid(&info) {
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
        match self.launch_terminal(&state, launch, server, &script) {
            Ok(record) => {
                self.unfollow(&launch.terminal);
                self.follow(&record.address, &launch.terminal);
                Ok(())
            }
            Err(err) => {
                let _ = std::fs::remove_file(&script);
                Err(err)
            }
        }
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
            .map_err(|err| TerminalError(format!("stage the text for {terminal}: {err}")))
    }

    fn submit_staged(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        let state = self.state_directory(false)?;
        let staged = Self::staged_path(&state, terminal);
        let text = std::fs::read_to_string(&staged)
            .map_err(|err| TerminalError(format!("nothing staged for {terminal}: {err}")))?;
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
                .map_err(|c| c.into_error("terminal.keys"));
        }
        match self.call(
            "terminal.send",
            &json!({ "terminal": record.address, "text": text, "force": false, "wait": false }),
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
        let translated: Vec<String> = keys.iter().map(|k| hc_key(k)).collect::<Result<_, _>>()?;
        let record = self.require_live_record(terminal)?;
        if !translated.is_empty() {
            self.call(
                "terminal.keys",
                &json!({ "terminal": record.address, "keys": translated }),
                CALL_LIMIT,
            )
            .map_err(|c| c.into_error("terminal.keys"))?;
        }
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
        Ok(self
            .live_record(terminal)?
            .map_or(Runner::Gone, |r| runner_of(terminal, &r)))
    }

    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, Runner)>, TerminalError> {
        let state = self.state()?;
        let gone = || {
            terminals
                .iter()
                .map(|(t, _)| (t.clone(), Runner::Gone))
                .collect()
        };
        let server = match self.identity() {
            ServerSeen::Gone => return Ok(gone()),
            ServerSeen::Answers(Some(s)) => s,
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
                Some((
                    t["address"].as_str()?,
                    (t["labels"][TERMINAL_LABEL].as_str(), json_pid(t)),
                ))
            })
            .collect();
        let Some(state) = state else {
            return Ok(gone());
        };
        terminals
            .iter()
            .map(|(terminal, _)| {
                let runner = match Self::record_in(&state, terminal)? {
                    Some(r)
                        if live.get(r.address.as_str()).is_some_and(|&(label, pid)| {
                            label == Some(terminal.as_str())
                                && (r.server == server
                                    || (r.leader.pid > 1 && pid == Some(r.leader.pid)))
                        }) =>
                    {
                        runner_of(terminal, &r)
                    }
                    _ => Runner::Gone,
                };
                Ok((terminal.clone(), runner))
            })
            .collect()
    }

    fn capture_tail(
        &self,
        terminal: &TerminalName,
        _workspace: &WorkspaceId,
        _lines: usize,
    ) -> Result<String, TerminalError> {
        let record = self.require_live_record(terminal)?;
        // Read the visible screen only (`lines: 0`): requesting history lines on an
        // alt-screen TUI triggers herdr-core's scroll stitcher, which locks input
        // and blasts full repaints to attached viewers during Observer/pane reads.
        let read = self
            .call(
                "terminal.read",
                &json!({ "terminal": record.address, "lines": 0 }),
                CAPTURE_LIMIT,
            )
            .map_err(|c| c.into_error("terminal.read"))?;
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
        let leaders: Vec<ProcessId> = record
            .leader
            .leads_its_session()
            .then_some(record.leader)
            .into_iter()
            .collect();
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
        let pid = json_pid(&info).or((record.leader.pid > 1).then_some(record.leader.pid));
        let osc_status = herdr_witness::OscStatus::from_json(&info["status"]);
        // Read the visible screen only (`lines: 0`): requesting history lines on an
        // alt-screen TUI triggers herdr-core's scroll stitcher, which locks interactive
        // input and resets attached viewers on every background poll.
        let screen = match self.call(
            "terminal.read",
            &json!({ "terminal": record.address, "lines": 0 }),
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
        reading.seq = match agents.last_readings.get(terminal) {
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

fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Sharded pool of embedded `spawn-hc` (`herdr-core`) daemons (`<session>-s0`, ...).
pub struct HerdrPool {
    shards: Vec<HerdrCoreHost>,
}

impl HerdrPool {
    /// Open a pool of `shards` independent embedded `herdr-core` sessions (`1..=MAX_SHARDS`).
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
        let hosts = (0..shards)
            .map(|i| {
                let session = if shards == 1 {
                    base_session.to_string()
                } else {
                    format!("{base_session}-s{i}")
                };
                HerdrCoreHost::on_session(program, &session, host_env.clone())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { shards: hosts })
    }

    /// Pin host-side transcript and project file operations beneath `projects` on shard 0.
    #[must_use]
    pub fn with_files_beneath(mut self, projects: crate::beneath::Beneath) -> Self {
        if let Some(first) = self.shards.first_mut() {
            first.core.beneath = Some(projects);
        }
        self
    }

    /// Number of shards in this pool.
    #[must_use]
    pub fn shard_count(&self) -> usize {
        self.shards.len()
    }

    /// Primary embedded `herdr-core` shard (`s0`).
    #[must_use]
    pub fn primary_core(&self) -> Option<&HerdrCoreHost> {
        self.shards.first()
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
    delegate_terminal_host_terminal_ops!(|self, terminal| self.shard(terminal));
    delegate_terminal_host_file_ops!(|self| self.shards[0]);

    fn server(&self) -> ServerSeen {
        if self.shards.len() == 1 {
            return self.shards[0].server();
        }
        if self
            .shards
            .iter()
            .any(|s| !matches!(s.server(), ServerSeen::Gone))
        {
            ServerSeen::Answers(None)
        } else {
            ServerSeen::Gone
        }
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
        for (orig_idx, (t, w)) in terminals.iter().enumerate() {
            buckets[self.shard_index(t)].push((orig_idx, t.clone(), w.clone()));
        }
        let mut collected = Vec::with_capacity(terminals.len());
        std::thread::scope(|scope| -> Result<(), TerminalError> {
            let handles: Vec<_> = buckets
                .into_iter()
                .enumerate()
                .filter(|(_, items)| !items.is_empty())
                .map(|(shard_idx, items)| {
                    let shard = &self.shards[shard_idx];
                    scope.spawn(move || {
                        let query: Vec<_> = items
                            .iter()
                            .map(|(_, t, w)| (t.clone(), w.clone()))
                            .collect();
                        let results = shard.runners(&query)?;
                        Ok::<_, TerminalError>(
                            items
                                .into_iter()
                                .zip(results)
                                .map(|((idx, _, _), (t, r))| (idx, t, r))
                                .collect::<Vec<_>>(),
                        )
                    })
                })
                .collect();
            for handle in handles {
                collected.extend(
                    handle.join().map_err(|_| {
                        TerminalError("herdr pool runners thread panicked".into())
                    })??,
                );
            }
            Ok(())
        })?;
        collected.sort_by_key(|(idx, _, _)| *idx);
        Ok(collected.into_iter().map(|(_, t, r)| (t, r)).collect())
    }

    fn terminate_waits(&self) -> bool {
        true
    }

    fn agent_changes(&self) -> Vec<TerminalName> {
        self.shards
            .iter()
            .flat_map(HerdrCoreHost::agent_changes)
            .collect()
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

fn hc_key(key: &str) -> Result<String, TerminalError> {
    const NAMED: &[(&str, &str)] = &[
        ("Enter", "enter"),
        ("KPEnter", "enter"),
        ("Escape", "esc"),
        ("Tab", "tab"),
        ("BTab", "shift+tab"),
        ("BSpace", "backspace"),
        ("Space", "space"),
        (" ", "space"),
        ("DC", "delete"),
        ("IC", "insert"),
        ("Home", "home"),
        ("End", "end"),
        ("PPage", "pageup"),
        ("NPage", "pagedown"),
        ("Up", "up"),
        ("Down", "down"),
        ("Left", "left"),
        ("Right", "right"),
    ];
    if let Some(&(_, mapped)) = NAMED.iter().find(|&&(k, _)| k == key) {
        return Ok(mapped.to_string());
    }
    let unknown = || TerminalError(format!("herdr-core has no key for the tmux key {key:?}"));
    if let Some(n) = key
        .strip_prefix('F')
        .and_then(|r| r.parse::<u8>().ok())
        .filter(|n| (1..=12).contains(n))
    {
        return Ok(format!("f{n}"));
    }
    for (prefix, modifier) in [("C-", "ctrl"), ("M-", "alt")] {
        if let Some(rest) = key.strip_prefix(prefix) {
            let base = if matches!(rest, "\\" | "backslash") {
                "backslash".to_string()
            } else {
                let mut cs = rest.chars();
                match (cs.next(), cs.next()) {
                    (Some(ch), None) if is_hc_literal_key(ch) || ch.is_ascii_uppercase() => {
                        ch.to_ascii_lowercase().to_string()
                    }
                    _ => return Err(unknown()),
                }
            };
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

fn is_hc_literal_key(ch: char) -> bool {
    ch.is_ascii_lowercase()
        || ch.is_ascii_digit()
        || matches!(
            ch,
            '`' | '\\' | '[' | ']' | ',' | '=' | '-' | '.' | '\'' | ';' | '/'
        )
}

fn wait_reconnect(shared: &EventState, backoff: &mut Duration) -> bool {
    let (guard, _) = shared
        .wake
        .wait_timeout_while(lock(&shared.agents), *backoff, |a| !a.stopped)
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
    let req_line = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "events.subscribe",
            "params": { "labels": { OWNER_LABEL: session } },
        })
    );
    stream.set_read_timeout(Some(CALL_LIMIT)).ok()?;
    stream.set_write_timeout(Some(CALL_LIMIT)).ok()?;
    (&stream).write_all(req_line.as_bytes()).ok()?;
    let mut reader = std::io::BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    reader.get_ref().set_read_timeout(None).ok()?;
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
    match value["method"].as_str().unwrap_or_default() {
        "missed" => {
            agents.mark_all();
            true
        }
        "event" => {
            if let Some(addr) = value["params"]["terminal"].as_str() {
                if let Some(terminal) = agents.addresses.get(addr).cloned() {
                    agents.mark(&terminal);
                }
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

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

#[cfg(target_os = "linux")]
fn elf_build_id(elf: &[u8]) -> Option<String> {
    let int = |at: usize, len: usize| {
        Some(
            elf.get(at..at.checked_add(len)?)?
                .iter()
                .rev()
                .fold(0usize, |n, &b| n << 8 | b as usize),
        )
    };
    if elf.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (table, size) = (int(0x20, 8)?, int(0x36, 2)?);
    (0..int(0x38, 2)?).find_map(|i| {
        let header = table.checked_add(i.checked_mul(size)?)?;
        if int(header, 4)? != 4 {
            return None;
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
                for b in id {
                    let _ = write!(hex, "{b:02x}");
                }
                return Some(hex);
            }
            at = desc_at.checked_add(desc.next_multiple_of(4))?;
        }
        None
    })
}
