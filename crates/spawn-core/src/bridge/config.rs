//! The Bridge's settings ([`BridgeConfig`]), the model relay an engine is

use std::sync::Arc;
use std::time::Duration;

use crate::driver::{AgentDriver, EngineHome};
use crate::event::ModelProfile;
use crate::port::{BridgeShard, EngineView, FileWatch, ShardCoveragePolicy};

/// Final checkpoints an ending execution tries on consecutive ticks before
pub const END_ATTEMPTS: u32 = 20;

/// How often a stalled end retries its final checkpoint, by the Bridge's
pub const END_RETRY_MS: i64 = 30_000;

/// Backstop captures one pass takes at most (see [`BridgeConfig::screen_refresh`]).
pub const BACKSTOPS_PER_PASS: usize = 8;

/// How often a Bridge records its engine check
pub const ENGINE_CHECK_RECORD_MS: i64 = 30_000;

/// The loopback relay engines reach their models through
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRelay {
    /// Base URL of the relay, `http://127.0.0.1:<port>`.
    pub url: String,
    /// The cheap profile's main model, also in its sonnet, opus and
    pub cheap_model: String,
    /// The small, fast model (the haiku slot) of every profile.
    pub small_model: String,
    /// The default profile's main model (`SPAWN_DEFAULT_MODEL`), and the
    pub default_model: Option<String>,
    /// The default profile's sonnet slot (`SPAWN_SONNET_MODEL`).
    pub sonnet_model: Option<String>,
    /// The default profile's opus slot (`SPAWN_OPUS_MODEL`).
    pub opus_model: Option<String>,
    /// The default profile's subagent model (`SPAWN_SUBAGENT_MODEL`).
    pub subagent_model: Option<String>,
}

/// Resolve `host` at `port` to every IP address it names, failing closed when empty.
pub fn resolve_host_addresses(host: &str, port: u16) -> Result<Vec<std::net::IpAddr>, String> {
    let authority = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let addrs: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(authority.as_str())
        .map_err(|e| format!("resolve {host}: {e}"))?
        .map(|addr| addr.ip())
        .collect();
    if addrs.is_empty() {
        return Err(format!("resolve {host}: no address"));
    }
    Ok(addrs)
}

impl ModelRelay {
    /// The main model `profile` pins through this relay; `None` keeps
    pub fn main_model(&self, profile: ModelProfile) -> Option<&str> {
        match profile {
            ModelProfile::Cheap => Some(&self.cheap_model),
            ModelProfile::Default => self.default_model.as_deref(),
        }
    }

    /// Whether the relay accepts connections now. Checked at every start,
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
}

/// Bridge settings.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// Absolute path of the `spawn` binary, which runs the engine (`spawn run`).
    pub spawn_program: String,
    /// Claude Code executable.
    pub claude_program: String,
    /// Extra environment for the engine process, for example the database
    pub environment: Vec<(String, String)>,
    /// Environment that replaces entries of `environment` for one session,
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
    pub input_attempts: usize,
    /// How soon an input that waits for its turn is claimed again: its lease
    pub input_wait_retry: Duration,
    /// Where Claude Code writes session transcripts (its `projects`
    pub claude_projects: String,
    /// A busy screen is recorded again this often while it stays busy, so
    pub screen_refresh: Duration,
    /// How long a live execution's transcript must hold still before its
    pub screen_quiet: Duration,
    /// The model relay, when Claude Code engines go through one.
    pub model_relay: Option<ModelRelay>,
    /// Where engines other than Claude Code live, by driver id
    pub engines: Vec<(String, EngineHome)>,
    /// The watch on the files the engines write (transcripts and exit
    pub watch: Option<Arc<dyn FileWatch>>,
    /// Environment decided again at every engine launch, after
    pub launch_environment: Option<Arc<dyn LaunchEnvironment>>,
    /// Whether the first [`Bridge::recover`](super::state::Bridge::recover) takes ownership of `worker` and
    pub lease_recovery: LeaseRecovery,
    /// Who answers an engine's startup trust dialog.
    pub trust_dialog: TrustDialog,
    /// Maximum workspace mounts allowed to run concurrently (`SPAWN_MAX_CONCURRENT_MOUNTS`).
    pub max_concurrent_mounts: usize,
    /// Maximum checkpoint commits allowed in parallel (`SPAWN_MAX_CONCURRENT_CHECKPOINTS`).
    pub max_concurrent_checkpoints: usize,
    /// Maximum idle backstop screen captures per pass (`SPAWN_BACKSTOPS_PER_PASS`).
    pub backstops_per_pass: usize,
    /// Maximum session directories inspected when fallback-binding a reported session
    pub session_scan_limit: usize,
    /// Horizontal shard assignment (`SPAWN_BRIDGE_SHARD`, e.g. `"0/4"`).
    pub shard: BridgeShard,
    /// Fail-closed policy for missing shard workers when `shard` partitions
    pub shard_coverage_policy: ShardCoveragePolicy,
    /// Whether an engine with no deny rules of its own
    pub engine_view: EngineViewPolicy,
    /// Opt-in filesystem view (`BwrapView` / `ContainerView`) wrapping for
    pub claude_view: ClaudeView,
    /// Maximum release interval for an input waiting on a busy pane (#109).
    pub input_wait_max_retry: Duration,
    /// Maximum claim attempts before an unready waiting input expires (#109).
    pub input_wait_max_attempts: u32,
    /// Maximum age since submission before an unready waiting input expires (#109).
    pub input_wait_ttl: Duration,
    /// How long a dropping Bridge waits for in-flight mount workers before detaching them.
    pub mount_drain: Duration,
}

/// The prefix of the reason a start of an engine this host cannot run
pub const ENGINE_UNAVAILABLE: &str = "engine_unavailable";

/// Whether a [`crate::driver::Guard::Sandbox`] engine runs inside a
#[derive(Debug, Clone)]
pub enum EngineViewPolicy {
    /// Only inside this view (`SPAWN_ENGINE_VIEW=required`, the default);
    Required(Result<Arc<dyn EngineView>, String>),
    /// Without one (`SPAWN_ENGINE_VIEW=off`, the owner's explicit choice).
    Off,
}

impl EngineViewPolicy {
    /// Required, with no view yet: the default of a [`BridgeConfig`].
    pub fn unconfigured() -> Self {
        Self::Required(Err("no filesystem view is configured".to_string()))
    }
}

/// Whether the first recover takes over the worker's leases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseRecovery {
    /// Take ownership of `worker` and recover its leases (the default).
    TakeOver,
    /// Leave the leases to their current owner.
    Skip,
}

/// Who answers an engine's startup trust dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDialog {
    /// The Bridge answers it itself (the default).
    Bridge,
    /// It is left for the owner (`SPAWN_MODE=off`).
    Owner,
}

/// Whether Claude Code runs inside the engine view (`SPAWN_CLAUDE_SANDBOX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeView {
    /// Outside any view (the default).
    Off,
    /// Inside the configured [`EngineViewPolicy`] view.
    Sandboxed,
}

/// Environment an engine gets only when it is safe at its launch (see
pub trait LaunchEnvironment: Send + Sync + std::fmt::Debug {
    /// The variables to add now; none when they are withheld (the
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
            lease_recovery: LeaseRecovery::TakeOver,
            trust_dialog: TrustDialog::Bridge,
            max_concurrent_mounts: MAX_CONCURRENT_MOUNTS,
            max_concurrent_checkpoints: MAX_CONCURRENT_CHECKPOINTS,
            backstops_per_pass: BACKSTOPS_PER_PASS,
            session_scan_limit: crate::port::DEFAULT_SESSION_SCAN_LIMIT,
            shard: BridgeShard::All,
            shard_coverage_policy: ShardCoveragePolicy::AllowIncomplete,
            engine_view: EngineViewPolicy::unconfigured(),
            claude_view: ClaudeView::Off,
            input_wait_max_retry: Duration::from_mins(1),
            input_wait_max_attempts: 30,
            input_wait_ttl: Duration::from_mins(15),
            mount_drain: Duration::from_secs(10),
        }
    }

    /// Bounded exponential backoff delay before retrying an input waiting on a
    pub fn input_wait_backoff(&self, attempt: u32) -> Duration {
        let factor = 1_u32 << attempt.saturating_sub(1).min(6);
        let cap = self.input_wait_max_retry.max(self.input_wait_retry);
        self.input_wait_retry.saturating_mul(factor).min(cap)
    }

    /// Where the engine of driver `id` lives: Claude Code's from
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

pub(super) const MAX_CONCURRENT_MOUNTS: usize = 16;

const MAX_CONCURRENT_CHECKPOINTS: usize = 16;
