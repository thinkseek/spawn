//! The Bridge's settings ([`BridgeConfig`]), the model relay an engine is
//! started behind ([`ModelRelay`]) and the engine-view policy.

use std::sync::Arc;
use std::time::Duration;

use crate::driver::{AgentDriver, EngineHome};
use crate::event::ModelProfile;
use crate::port::{BridgeShard, EngineView, FileWatch, ShardCoveragePolicy};

/// Final checkpoints an ending execution tries on consecutive ticks before
/// its end counts as stalled: the terminal is killed, the workspace stays
/// mounted, `execution.end_stalled` asks for attention, and the checkpoint is
/// retried every [`END_RETRY_MS`]. A workspace is unmounted only after its
/// final checkpoint commits, or on a `discard` command.
pub const END_ATTEMPTS: u32 = 20;

/// How often a stalled end retries its final checkpoint, by the Bridge's
/// clock.
pub const END_RETRY_MS: i64 = 30_000;

/// Backstop captures one pass takes at most (see [`BridgeConfig::screen_refresh`]):
/// the screens that fell due are read over the next passes, so a fleet does
/// not spend one pass capturing every pane and holding the next command.
pub const BACKSTOPS_PER_PASS: usize = 8;

/// How often a Bridge records its engine check
/// ([`CommandQueue::record_engine_check`](crate::port::CommandQueue::record_engine_check))
/// when the engines it saw running did not change: on its first pass after
/// it takes its name and on every change, then once per this interval. A
/// reader trusts the record for four times as long (spawn-postgres
/// `spawn_watched`, 2 minutes).
pub const ENGINE_CHECK_RECORD_MS: i64 = 30_000;

/// The loopback relay engines reach their models through
/// (`scripts/model-relay.py`), and the models each profile names. The relay
/// routes `deepseek-*` models to DeepSeek with its own key and everything
/// else to Claude Code's gateway with the engine's own credentials, so
/// Spawn holds neither.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRelay {
    /// Base URL of the relay, `http://127.0.0.1:<port>`.
    pub url: String,
    /// The cheap profile's main model, also in its sonnet, opus and
    /// subagent slots.
    pub cheap_model: String,
    /// The small, fast model (the haiku slot) of every profile.
    pub small_model: String,
    /// The default profile's main model (`SPAWN_DEFAULT_MODEL`), and the
    /// sonnet, opus and subagent slots' unless they name their own. Unset
    /// keeps Claude Code's own main model (issue #79).
    pub default_model: Option<String>,
    /// The default profile's sonnet slot (`SPAWN_SONNET_MODEL`).
    pub sonnet_model: Option<String>,
    /// The default profile's opus slot (`SPAWN_OPUS_MODEL`).
    pub opus_model: Option<String>,
    /// The default profile's subagent model (`SPAWN_SUBAGENT_MODEL`).
    pub subagent_model: Option<String>,
}

impl ModelRelay {
    /// The main model `profile` pins through this relay; `None` keeps
    /// Claude Code's own.
    pub fn main_model(&self, profile: ModelProfile) -> Option<&str> {
        match profile {
            ModelProfile::Cheap => Some(&self.cheap_model),
            ModelProfile::Default => self.default_model.as_deref(),
        }
    }

    /// Whether the relay accepts connections now. Checked at every start,
    /// so a relay that comes back is used again without a restart.
    pub fn reachable(&self) -> bool {
        let address = self
            .url
            .split_once("://")
            .map_or(self.url.as_str(), |(_, rest)| rest);
        let address = address.split('/').next().unwrap_or_default();
        let Ok(mut addresses) = std::net::ToSocketAddrs::to_socket_addrs(address) else {
            return false;
        };
        addresses.any(|address| {
            std::net::TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
        })
    }

    /// Whether the relay serves Seed Serving's models (the `ccr` engine)
    /// now: its `GET /healthz` answers `200` with `"ok": true` and
    /// `"ccr_ready": true` (a CCR URL and a usable key on it,
    /// `scripts/model-relay.py`), within [`CCR_HEALTH_LIMIT`]. The one
    /// check the capability probe, the startup preflight and the Bridge's
    /// `ccr` start all make. Why not names no address, path, credential or
    /// body. Plain `http://` only, as the relay listens on loopback; the
    /// request goes to the URL's host and port.
    pub fn ccr_ready(&self) -> Result<(), String> {
        use std::io::{Read as _, Write as _};
        let rest = self
            .url
            .strip_prefix("http://")
            .ok_or_else(|| "its URL is not http://".to_string())?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let authority = authority.rsplit('@').next().unwrap_or_default();
        let deadline = std::time::Instant::now() + CCR_HEALTH_LIMIT;
        let candidates = std::net::ToSocketAddrs::to_socket_addrs(authority)
            .map_err(|error| format!("its address does not resolve ({})", error.kind()))?;
        let mut stream = None;
        for candidate in candidates {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            if let Ok(connected) = std::net::TcpStream::connect_timeout(&candidate, left) {
                stream = Some(connected);
                break;
            }
        }
        let mut stream = stream.ok_or_else(|| "it refuses connections".to_string())?;
        let left = deadline
            .saturating_duration_since(std::time::Instant::now())
            .max(Duration::from_millis(1));
        let failed = |error: std::io::Error| format!("its health check failed ({})", error.kind());
        stream.set_read_timeout(Some(left)).map_err(failed)?;
        stream.set_write_timeout(Some(left)).map_err(failed)?;
        let request =
            format!("GET /healthz HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).map_err(failed)?;
        let mut answer = Vec::new();
        stream
            .take(CCR_HEALTH_MAX_BYTES)
            .read_to_end(&mut answer)
            .map_err(|error| format!("its health check did not answer ({})", error.kind()))?;
        ccr_health_answer(&answer)
    }
}

/// The longest a relay's `GET /healthz` may take, connect included
/// ([`ModelRelay::ccr_ready`]).
pub const CCR_HEALTH_LIMIT: Duration = Duration::from_secs(3);

/// The most of a relay's `/healthz` answer [`ModelRelay::ccr_ready`] reads.
const CCR_HEALTH_MAX_BYTES: u64 = 64 * 1024;

/// Why a relay that answers is not ready for `ccr`.
pub const CCR_NOT_READY: &str = "it serves no CCR route (its /healthz says no \"ccr_ready\": \
                                 CCR_ANTHROPIC_URL or the CCR key is not set on it)";

/// Whether a relay's `/healthz` `answer` (the HTTP response's bytes) says
/// it serves CCR: status `200` and a JSON body with `"ok": true` and
/// `"ccr_ready": true`. The status is named in why not only when it is
/// three ASCII digits (else "an invalid status"), never the raw text.
pub fn ccr_health_answer(answer: &[u8]) -> Result<(), String> {
    let split = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "its health check answer is not HTTP".to_string())?;
    let (head, body) = (&answer[..split], &answer[split + 4..]);
    let status = head
        .split(|byte| *byte == b'\n')
        .next()
        .and_then(|line| {
            line.split(u8::is_ascii_whitespace)
                .filter(|word| !word.is_empty())
                .nth(1)
        })
        .unwrap_or_default();
    if status.len() != 3 || !status.iter().all(u8::is_ascii_digit) {
        return Err("its health check answered an invalid status".to_string());
    }
    if status != b"200".as_slice() {
        return Err(format!(
            "its health check answered HTTP {}",
            String::from_utf8_lossy(status)
        ));
    }
    let health: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| CCR_NOT_READY.to_string())?;
    let says = |name: &str| health.get(name).and_then(serde_json::Value::as_bool) == Some(true);
    if says("ok") && says("ccr_ready") {
        Ok(())
    } else {
        Err(CCR_NOT_READY.to_string())
    }
}

/// Bridge settings.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Absolute path of the `spawn` binary, which runs the engine (`spawn run`).
    pub spawn_program: String,
    /// Claude Code executable.
    pub claude_program: String,
    /// Extra environment for the engine process, for example the database
    /// URL that the hook and the runner need.
    pub environment: Vec<(String, String)>,
    /// Environment that replaces entries of `environment` for one session,
    /// for example a different database login for the supervisor.
    pub session_environment: Vec<(String, Vec<(String, String)>)>,
    /// Worker name recorded in the lease.
    pub worker: String,
    /// Lease duration of one command.
    pub lease_ttl: Duration,
    /// Commands handled per tick.
    pub max_commands_per_tick: usize,
    /// Attempts to find a ready input box before typing.
    pub ready_attempts: usize,
    /// Delay between ready attempts, and between input attempts.
    pub ready_interval: Duration,
    /// Attempts of an input whose terminal call failed (a capture, or the
    /// staging of its text) while the terminal is still there. A pane that
    /// reads as not ready refuses an input of Spawn's own loops at once
    /// ([`PANE_NOT_READY`](super::input_rules::PANE_NOT_READY)); any other input waits ([`waits`](super::input_rules::waits)).
    pub input_attempts: usize,
    /// How soon an input that waits for its turn is claimed again: its lease
    /// is released for this long ([`CommandQueue::release`](crate::port::CommandQueue::release)), so a busy pane
    /// is read about this often until it takes the input.
    pub input_wait_retry: Duration,
    /// Where Claude Code writes session transcripts (its `projects`
    /// directory), as the terminal host sees it.
    pub claude_projects: String,
    /// A busy screen is recorded again this often while it stays busy, so
    /// the Observer keeps a current fact for a long turn. It is also the
    /// backstop of a screen that changes with nothing in the transcript (a
    /// dialog, a crash to a shell): every live pane is captured at least
    /// this often.
    pub screen_refresh: Duration,
    /// How long a live execution's transcript must hold still before its
    /// pane is read for what the transcript cannot say: the prompt is back.
    /// A turn's end is read from the transcript as soon as the file changes;
    /// this is how long after the last line the screen is compared with what
    /// was recorded. Shorter is readier sooner and costs more captures.
    pub screen_quiet: Duration,
    /// The model relay, when Claude Code engines go through one.
    pub model_relay: Option<ModelRelay>,
    /// Where engines other than Claude Code live, by driver id
    /// ([`BridgeConfig::engine_home`]). Claude Code's home is always
    /// `claude_program` and `claude_projects`, whatever this holds. An
    /// engine with no home here is not enabled on this host
    /// (`SPAWN_ENGINES`): a start naming it is refused.
    pub engines: Vec<(String, EngineHome)>,
    /// The watch on the files the engines write (transcripts and exit
    /// statuses), when the host has one. `None` reads every live execution's
    /// files on every pass, as Spawn did before watches: correct, and the
    /// cost grows with the fleet.
    pub watch: Option<Arc<dyn FileWatch>>,
    /// Environment decided again at every engine launch, after
    /// `environment` and before `session_environment`: the fleet's test
    /// database, given only once it is known not to be the gates' server or
    /// the live one.
    pub launch_environment: Option<Arc<dyn LaunchEnvironment>>,
    /// Whether the first [`Bridge::recover`](super::state::Bridge::recover) takes ownership of `worker` and
    /// makes its previous process's unfinished leases claimable at once
    /// ([`CommandQueue::recover_worker`](crate::port::CommandQueue::recover_worker)). The resident `spawn loop` does; a
    /// one-shot `spawn tick` does not, so it neither holds the worker nor
    /// expires a lease a live holder (a loop, or a claim made without the
    /// ownership protocol) still has: those wait out their TTL, as before.
    pub recover_worker_leases: bool,
    /// Whether the Bridge answers an engine's startup trust dialog itself
    /// (audited, as `key` commands of [`RESOLVE_PRINCIPAL`](super::input_rules::RESOLVE_PRINCIPAL)). `true` by
    /// default; `false` under `SPAWN_AUTO_APPROVE=off`, where nothing is
    /// answered automatically: a start that shows the dialog waits, until
    /// its readiness limit, for someone to answer it in the engine's
    /// terminal itself (a key sent through Spawn queues behind the start);
    /// if nobody does, the start fails naming the dialog and the switch
    /// ([`TRUST_OFF`](super::input_rules::TRUST_OFF)).
    pub auto_trust: bool,
    /// Maximum workspace mounts allowed to run concurrently (`SPAWN_MAX_CONCURRENT_MOUNTS`).
    pub max_concurrent_mounts: usize,
    /// Maximum checkpoint commits allowed in parallel (`SPAWN_MAX_CONCURRENT_CHECKPOINTS`).
    pub max_concurrent_checkpoints: usize,
    /// Maximum idle backstop screen captures per pass (`SPAWN_BACKSTOPS_PER_PASS`).
    pub backstops_per_pass: usize,
    /// Maximum session directories inspected when fallback-binding a reported session
    /// (`SPAWN_LIST_DIRS_LIMIT`).
    pub session_scan_limit: usize,
    /// Horizontal shard assignment (`SPAWN_BRIDGE_SHARD`, e.g. `"0/4"`).
    /// Defaults to [`BridgeShard::All`], preserving single-Bridge behavior.
    pub shard: BridgeShard,
    /// Fail-closed policy for missing shard workers when `shard` partitions
    /// work across multiple workers (`total > 1`). Defaults to
    /// [`ShardCoveragePolicy::AllowIncomplete`] for unit tests that drive a
    /// partial [`BridgeConfig`] directly; CLI production builds enforce
    /// [`ShardCoveragePolicy::RequireComplete`] unless explicitly opted out.
    pub shard_coverage_policy: ShardCoveragePolicy,
    /// Whether an engine with no deny rules of its own
    /// ([`crate::driver::Guard::Sandbox`]) runs inside a filesystem view
    /// (decision C2, N6; `SPAWN_ENGINE_VIEW`). Required by default, and
    /// with no view: such an engine is refused (`engine_unavailable`)
    /// until the host hands one over. Claude Code runs in one only when
    /// `claude_sandbox` (`SPAWN_CLAUDE_SANDBOX=1`) is set.
    pub engine_view: EngineViewPolicy,
    /// Opt-in filesystem view (`BwrapView` / `ContainerView`) wrapping for
    /// Claude Code (`SPAWN_CLAUDE_SANDBOX`). Default `false` so Claude Code's
    /// built-in deny rules stay self-contained unless explicitly sandboxed.
    pub claude_sandbox: bool,
    /// Maximum release interval for an input waiting on a busy pane (#109).
    pub input_wait_max_retry: Duration,
    /// Maximum claim attempts before an unready waiting input expires (#109).
    pub input_wait_max_attempts: u32,
    /// Maximum age since submission before an unready waiting input expires (#109).
    pub input_wait_ttl: Duration,
}

/// The prefix of the reason a start of an engine this host cannot run
/// safely is refused with: the delivery's escalation names the same.
pub const ENGINE_UNAVAILABLE: &str = "engine_unavailable";

/// Whether a [`crate::driver::Guard::Sandbox`] engine runs inside a
/// filesystem view ([`BridgeConfig::engine_view`]).
#[derive(Debug, Clone)]
pub enum EngineViewPolicy {
    /// Only inside this view (`SPAWN_ENGINE_VIEW=required`, the default);
    /// the error says why this host has none, and such an engine does not
    /// start.
    Required(Result<Arc<dyn EngineView>, String>),
    /// Without one (`SPAWN_ENGINE_VIEW=off`, the owner's explicit choice):
    /// the engine sees whatever its uid sees, as before N6.
    Off,
}

impl EngineViewPolicy {
    /// Required, with no view yet: the default of a [`BridgeConfig`].
    pub fn unconfigured() -> Self {
        Self::Required(Err("no filesystem view is configured".to_string()))
    }
}

/// Environment an engine gets only when it is safe at its launch (see
/// [`BridgeConfig::launch_environment`]). Asked at every launch, so what
/// was withheld at one is given at a later one once it checks out.
pub trait LaunchEnvironment: Send + Sync + std::fmt::Debug {
    /// The variables to add now; none when they are withheld (the
    /// implementation says why where the owner reads it).
    fn environment(&self) -> Vec<(String, String)>;
}

impl BridgeConfig {
    /// Defaults for one worker.
    pub fn new(worker: &str) -> Self {
        Self {
            spawn_program: "spawn".to_string(),
            claude_program: "claude".to_string(),
            environment: Vec::new(),
            session_environment: Vec::new(),
            worker: worker.to_string(),
            lease_ttl: Duration::from_mins(2),
            max_commands_per_tick: 64,
            ready_attempts: 40,
            ready_interval: Duration::from_millis(250),
            input_attempts: 4,
            input_wait_retry: Duration::from_secs(1),
            claude_projects: "/root/.claude/projects".to_string(),
            screen_refresh: Duration::from_secs(30),
            screen_quiet: Duration::from_millis(500),
            model_relay: None,
            engines: Vec::new(),
            watch: None,
            launch_environment: None,
            recover_worker_leases: true,
            auto_trust: true,
            max_concurrent_mounts: MAX_CONCURRENT_MOUNTS,
            max_concurrent_checkpoints: MAX_CONCURRENT_CHECKPOINTS,
            backstops_per_pass: BACKSTOPS_PER_PASS,
            session_scan_limit: crate::port::DEFAULT_SESSION_SCAN_LIMIT,
            shard: BridgeShard::All,
            shard_coverage_policy: ShardCoveragePolicy::AllowIncomplete,
            engine_view: EngineViewPolicy::unconfigured(),
            claude_sandbox: false,
            input_wait_max_retry: Duration::from_mins(1),
            input_wait_max_attempts: 30,
            input_wait_ttl: Duration::from_mins(15),
        }
    }

    /// Bounded exponential backoff delay before retrying an input waiting on a
    /// busy pane (#109).
    pub fn input_wait_backoff(&self, attempt: u32) -> Duration {
        let factor = 1_u32 << attempt.saturating_sub(1).min(6);
        let cap = self.input_wait_max_retry.max(self.input_wait_retry);
        self.input_wait_retry.saturating_mul(factor).min(cap)
    }

    /// Where the engine of driver `id` lives: Claude Code's from
    /// `claude_program` and `claude_projects`, another's from `engines`;
    /// `None` for an engine with no home here.
    pub fn engine_home(&self, id: &str) -> Option<EngineHome> {
        if id == crate::driver::DEFAULT {
            return Some(EngineHome {
                program: self.claude_program.clone(),
                sessions: self.claude_projects.clone(),
                model: None,
                data_dir: None,
                isolate_brain: false,
            });
        }
        self.engines
            .iter()
            .find(|(known, _)| known == id)
            .map(|(_, home)| home.clone())
    }

    /// The home of `driver`, else Claude Code's.
    pub(super) fn home_of(&self, driver: &dyn AgentDriver) -> EngineHome {
        self.engine_home(driver.id()).unwrap_or_else(|| EngineHome {
            program: self.claude_program.clone(),
            sessions: self.claude_projects.clone(),
            model: None,
            data_dir: None,
            isolate_brain: false,
        })
    }
}

/// The number of workspace copies that may run at once.
pub(super) const MAX_CONCURRENT_MOUNTS: usize = 16;

/// Bounded parallelism when committing turn checkpoints across sessions.
const MAX_CONCURRENT_CHECKPOINTS: usize = 16;
