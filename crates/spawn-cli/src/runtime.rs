//! Assembly of the Bridge and the Observer over one store and the host
//! adapters (git workspaces, Herdr terminals, judge).

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_core::bridge::{Bridge, BridgeConfig, BridgeShard, LaunchEnvironment, ModelRelay};
use spawn_core::observe::{Observer, StateJudge};
use spawn_core::port::{CommandQueue, EventLog, StartWorkspaceHook, TerminalHost, WorkspaceStore};
use spawn_jev::{JevConfig, JevJudge};

use crate::Flags;
use crate::config::{
    WorkspaceSettings, env_or, env_value, open_store, required_env, spawn_program, workspace_root,
};
use crate::{context, sources, supervise};

/// The Bridge and the Observer, and the database session they read and
/// write through.
pub(crate) struct Runtime {
    pub(crate) bridge: Bridge,
    pub(crate) observer: Observer,
    /// The one store the two hold: the Bridge's log and queue, the
    /// Observer's log and context, the workspaces and the judge's watch.
    store: Arc<spawn_postgres::PostgresStore>,
}

impl Runtime {
    /// The Bridge and the Observer rebuilt from one replay of the log: the
    /// Observer folds each batch the Bridge's recovery reads, so a start
    /// reads the log once, not once each.
    pub(crate) fn recovered(
        mut bridge: Bridge,
        mut observer: Observer,
        store: Arc<spawn_postgres::PostgresStore>,
    ) -> Result<Self, String> {
        observer
            .recover_from(|fold| bridge.recover_beside(fold))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            bridge,
            observer,
            store,
        })
    }

    /// After a pass that could not reach the database: the store opens a
    /// new session in place of its old one, the Bridge's worker taken again
    /// on it ([`spawn_postgres::PostgresStore::reconnect`]). The Bridge and
    /// the Observer keep what they folded of the log, which is still the
    /// log: an outage costs no replay. The worker's new registration has no
    /// engine check yet (`spawn_watched` trusts only the lock holder's own),
    /// so the Bridge's next pass records one from the new session
    /// ([`Bridge::name_retaken`]).
    pub(crate) fn reconnect(&mut self) -> Result<(), String> {
        self.store.reconnect().map_err(|error| error.to_string())?;
        self.bridge.name_retaken();
        Ok(())
    }
}

/// Build the Bridge and the Observer over one store.
///
/// Both keep the event-log cursor in memory, so the resident loop builds
/// them once, from one replay of the log the two fold together. Rebuilding
/// them per step would replay the whole log on every tick, and that cost
/// grows with the log.
///
/// The resident loop's Bridge owns its worker and makes its previous
/// process's unfinished leases claimable at once
/// ([`BridgeConfig::recover_worker_leases`]).
pub(crate) fn runtime(flags: &Flags) -> Result<Runtime, String> {
    runtime_with(flags, true)
}

/// The runtime of one `spawn tick`: its Bridge takes no ownership of the
/// worker and expires no lease, so a tick beside a live holder (a loop, or a
/// claim made without the ownership protocol) leaves that lease to run out.
pub(crate) fn tick_runtime(flags: &Flags) -> Result<Runtime, String> {
    runtime_with(flags, false)
}

fn runtime_with(flags: &Flags, recover_worker_leases: bool) -> Result<Runtime, String> {
    // The Bridge merges main into branches with `git --attr-source`.
    crate::config::require_git()?;
    let store = Arc::new(open_store()?);
    let repo = flags
        .get("repo")
        .or_else(|| env_value("SPAWN_GIT_REPO"))
        .ok_or_else(|| "--repo or SPAWN_GIT_REPO is required".to_string())?;
    let root = workspace_root(flags)
        .ok_or_else(|| "--root or SPAWN_WORKSPACE_ROOT is required".to_string())?;
    // Every agent's workspace comes from its mission's source; agents no
    // mission owns use the default repository. Every store is the one
    // engine `SPAWN_WORKSPACE_BACKEND` chose for the root.
    let root_path = std::path::Path::new(&root);
    let settings = WorkspaceSettings::from_env(root_path)?;
    let default_store =
        settings.store_with_pg(std::path::Path::new(&repo), root_path, store.clone())?;
    let factory = settings.factory(root_path);
    let missions =
        sources::MissionWorkspaces::new(&default_store, root_path, store.clone(), factory);
    // A push queued by the last process and lost with it is made now.
    if let Err(error) = missions.republish() {
        eprintln!("sources: {error}; a push lost with the last process waits for its next");
    }
    let workspaces: Arc<dyn WorkspaceStore> = Arc::new(missions);
    let mut host = crate::config::terminal_host()?;
    let herdr_backend = true;
    let mut config = bridge_config_for(herdr_backend, std::path::Path::new(&root))?;
    let judge_url = resolve_judge_url(flags, env_value);
    config.model_relay = startup_model_preflight(config.model_relay.take(), judge_url.as_deref())?;
    config.recover_worker_leases = recover_worker_leases;
    // The transcript archive's credential mask (objective 175): the
    // installed collector's places, or a stand-in honoured only in a gate's
    // sandbox and only for roots outside the account's home, said in one
    // line. With a stand-in both roots are pinned, and every file below them
    // is reached without following a link. An enabled engine's own home
    // (agy's, `SPAWN_ENGINES`) holds transcripts the archive copies too, so
    // the mask covers it; Claude Code alone (the default) adds none.
    let mut roots = vec![
        std::path::PathBuf::from(&root),
        std::path::PathBuf::from(&config.claude_projects),
    ];
    for (_, home) in &config.engines {
        for path in home.transcript_roots(None) {
            if !roots.contains(&path) {
                roots.push(path);
            }
        }
    }
    let (archive_mask, stand_in) = spawn_host::archive_mask::CollectorMask::from_config(
        &roots,
        &crate::config::collector_mask_config(),
    );
    if let Some(stand_in) = &stand_in {
        eprintln!("{}", stand_in.said());
    }
    if let Err(why) = archive_mask.preflight() {
        if crate::config::env_value("SPAWN_ARCHIVE_MASK_STRICT").as_deref() == Some("1") {
            return Err(format!("archive mask preflight failed: {why}"));
        }
        eprintln!("spawn loop WARNING: archive mask preflight: {why}");
    }
    let pinned = spawn_host::archive_mask::loop_roots(
        stand_in.as_ref(),
        &roots[0],
        &roots[1],
        &spawn_host::home::Home::of_account(),
    )?;
    if let Some(projects) = pinned.projects {
        host = host.with_files_beneath(projects);
    }
    let terminals: Arc<dyn TerminalHost> = Arc::new(host);

    let log: Arc<dyn EventLog> = store.clone();
    let queue: Arc<dyn CommandQueue> = store.clone();
    // Beside the workspaces: the transcripts are the agents' history,
    // reached from the workspace root (pinned with a stand-in).
    let transcripts = spawn_host::LocalTranscriptArchive::for_loop(pinned.workspace);
    // This Bridge types each message's marker: the first loop that did
    // is recorded once (`host.messages_marked`), from when a command never
    // typed is a message whose taking is tracked (crate::alerts,
    // `message_not_taken`). A login that may not record it types the
    // markers all the same.
    let marked = serde_json::json!({
        "type": "host.messages_marked",
        "started_at_ms": store.now_ms().unwrap_or_default(),
    });
    if let Err(error) = store.host_record(&marked) {
        eprintln!("spawn: host.messages_marked: {error}");
    }
    let bridge = Bridge::new(
        Arc::clone(&log),
        queue,
        workspaces,
        Arc::clone(&terminals),
        config,
    )
    .with_transcript_archive(Arc::new(transcripts))
    .with_archive_mask(Arc::new(archive_mask))
    .with_start_workspace_hook(context_start_hook(&store, root_path)?);

    let context = context::HostContext::new(Arc::clone(&store), terminals);
    let mut observer = Observer::new(log).with_context(Arc::new(context));
    if let Some(judge) = judge(flags) {
        // Every call watched: its crossings between answering and failing
        // are recorded (`host.judge`), what the `judge_down` alert reads.
        let watched = crate::judge_watch::WatchedJudge::new(judge, store.clone());
        observer = observer.with_judge(Arc::new(watched));
    }
    Runtime::recovered(bridge, observer, store)
}

/// The Bridge's workspace hook: a contracted task's context is written
/// into the workspace its start or resume mounted, before the engine is
/// launched, and its delivery typed into a live worker is checked and its
/// context written right before the text is typed (`deliver::prepare`
/// writes it into a workspace already there when the order is queued),
/// from the context store of the host whose workspaces are under `root`,
/// for the dispatcher's and the liveness loop's commands.
fn context_start_hook(
    store: &Arc<spawn_postgres::PostgresStore>,
    root: &Path,
) -> Result<Arc<dyn StartWorkspaceHook>, String> {
    Ok(Arc::new(crate::deliver::context_start_hook(
        Arc::clone(store),
        crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root),
        &[crate::dispatch::DISPATCHER, crate::recover::RECOVERER],
    )))
}

/// Whether the Bridge answers an engine's startup trust dialog itself
/// under `mode` (`SPAWN_AUTO_APPROVE`): under every mode but `off`.
fn auto_trust(mode: crate::resolve::Mode) -> bool {
    mode != crate::resolve::Mode::Off
}

fn parse_bounded_usize(
    lookup: &dyn Fn(&str) -> Option<String>,
    var: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    let Some(raw) = lookup(var).filter(|text| !text.trim().is_empty()) else {
        return Ok(default);
    };
    let trimmed = raw.trim();
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "{var}={trimmed:?} must be a whole number from {min} to {max}"
        ));
    }
    match trimmed.parse::<usize>() {
        Ok(value) if (min..=max).contains(&value) => Ok(value),
        _ => Err(format!(
            "{var}={trimmed:?} must be a whole number from {min} to {max}"
        )),
    }
}

fn parse_shard_coverage_policy(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<spawn_core::bridge::ShardCoveragePolicy, String> {
    let Some(raw) =
        lookup("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS").filter(|text| !text.trim().is_empty())
    else {
        return Ok(spawn_core::bridge::ShardCoveragePolicy::RequireComplete);
    };
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(spawn_core::bridge::ShardCoveragePolicy::AllowIncomplete),
        "0" | "false" | "no" | "off" => {
            Ok(spawn_core::bridge::ShardCoveragePolicy::RequireComplete)
        }
        _ => Err(format!(
            "SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS={trimmed:?} must be a boolean (true/false/1/0/yes/no/on/off)"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BridgeScaling {
    max_commands_per_tick: usize,
    backstops_per_pass: usize,
    max_concurrent_mounts: usize,
    max_concurrent_checkpoints: usize,
    session_scan_limit: usize,
    shard: BridgeShard,
    shard_coverage_policy: spawn_core::bridge::ShardCoveragePolicy,
}

fn parse_bridge_shard(lookup: &dyn Fn(&str) -> Option<String>) -> Result<BridgeShard, String> {
    match lookup("SPAWN_BRIDGE_SHARD") {
        None => Ok(BridgeShard::All),
        Some(raw) => BridgeShard::parse(&raw)
            .map_err(|reason| format!("SPAWN_BRIDGE_SHARD={raw:?} is invalid: {reason}")),
    }
}

fn parse_bridge_scaling(lookup: &dyn Fn(&str) -> Option<String>) -> Result<BridgeScaling, String> {
    Ok(BridgeScaling {
        max_commands_per_tick: parse_bounded_usize(
            lookup,
            "SPAWN_MAX_COMMANDS_PER_TICK",
            64,
            1,
            1024,
        )?,
        backstops_per_pass: parse_bounded_usize(lookup, "SPAWN_BACKSTOPS_PER_PASS", 8, 1, 256)?,
        max_concurrent_mounts: parse_bounded_usize(
            lookup,
            "SPAWN_MAX_CONCURRENT_MOUNTS",
            16,
            1,
            256,
        )?,
        max_concurrent_checkpoints: parse_bounded_usize(
            lookup,
            "SPAWN_MAX_CONCURRENT_CHECKPOINTS",
            16,
            1,
            256,
        )?,
        session_scan_limit: parse_bounded_usize(
            lookup,
            "SPAWN_LIST_DIRS_LIMIT",
            spawn_core::port::DEFAULT_SESSION_SCAN_LIMIT,
            1,
            16_384,
        )?,
        shard: parse_bridge_shard(lookup)?,
        shard_coverage_policy: parse_shard_coverage_policy(lookup)?,
    })
}

fn default_worker_name(lookup: &dyn Fn(&str) -> Option<String>, shard: BridgeShard) -> String {
    if let Some(worker) = lookup("SPAWN_WORKER").filter(|text| !text.trim().is_empty()) {
        return worker;
    }
    match shard {
        BridgeShard::All => "spawn-worker".to_string(),
        BridgeShard::Partition(partition) => {
            format!(
                "spawn-worker-shard-{}-of-{}",
                partition.index(),
                partition.total()
            )
        }
    }
}

/// Build `BwrapView` config, enabling v2 sandbox features (`canonical_workspace`,
/// whitelist `$HOME`, per-worker `brain/`) strictly on the Herdr backend, and
/// mounting an opt-in shared host build cache directory read-write when enabled.
pub(crate) fn view_config_for_backend(
    lookup: &dyn Fn(&str) -> Option<String>,
    herdr_backend: bool,
) -> spawn_host::ViewConfig {
    let ws_root = lookup("SPAWN_WORKSPACE_ROOT")
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from);
    let shared_cache = resolve_shared_build_cache(lookup, ws_root.as_deref())
        .ok()
        .flatten();
    view_config_for_backend_with_cache(lookup, herdr_backend, shared_cache.as_deref())
}

/// Like [`view_config_for_backend`], binding `shared_cache_root` read-write
/// when `Some`.
pub(crate) fn view_config_for_backend_with_cache(
    lookup: &dyn Fn(&str) -> Option<String>,
    herdr_backend: bool,
    shared_cache_root: Option<&Path>,
) -> spawn_host::ViewConfig {
    let mut cfg = spawn_host::ViewConfig::from_env(lookup);
    if !herdr_backend {
        cfg.canonical_workspace = None;
        cfg.home_isolation = spawn_host::HomeIsolation::Blacklist;
        cfg.engines.disable_agy_brain_isolation();
    }
    if let Some(cache_root) = shared_cache_root {
        apply_shared_build_cache_mount(&mut cfg, cache_root);
    }
    cfg
}

/// Programs and environment the Bridge puts into every terminal it starts.
fn bridge_config_for(herdr_backend: bool, workspace_root: &Path) -> Result<BridgeConfig, String> {
    let scaling = parse_bridge_scaling(&env_value)?;
    let mut config = BridgeConfig::new(&default_worker_name(&env_value, scaling.shard));
    config.spawn_program = spawn_program();
    config.claude_program = env_or("SPAWN_CLAUDE_PROGRAM", "claude");
    config.claude_projects = claude_projects();
    config.engines = engines_for(env_value, herdr_backend)?;
    config.max_commands_per_tick = scaling.max_commands_per_tick;
    config.ready_attempts =
        parse_bounded_usize(&env_value, "SPAWN_BRIDGE_READY_ATTEMPTS", 40, 1, 240)?;
    config.max_concurrent_mounts = scaling.max_concurrent_mounts;
    config.max_concurrent_checkpoints = scaling.max_concurrent_checkpoints;
    config.backstops_per_pass = scaling.backstops_per_pass;
    config.session_scan_limit = scaling.session_scan_limit;
    config.shard = scaling.shard;
    config.shard_coverage_policy = scaling.shard_coverage_policy;
    let shared_cache = prepare_shared_build_caches(&env_value, workspace_root)?;
    config.claude_sandbox = claude_sandbox_enabled(&env_value);
    let (policy, said) = bridge_engine_view(
        &env_value,
        &config.engines,
        herdr_backend,
        shared_cache.root.as_deref(),
    );
    if let Some(said) = said {
        eprintln!("{said}");
    }
    config.engine_view = policy;
    config.model_relay = model_relay();
    // SPAWN_AUTO_APPROVE=off: not even the startup trust dialog is answered
    // automatically (`crate::resolve`).
    config.auto_trust = auto_trust(crate::resolve::Mode::from_env().0);
    config.screen_quiet = std::time::Duration::from_millis(
        env_value("SPAWN_SCREEN_QUIET_MS")
            .and_then(|text| text.parse().ok())
            .unwrap_or(500),
    );
    // The engines' files are watched, so a pass reads a transcript or an
    // exit status when it changed and not on every pass. A host with no
    // watch reads them every pass, as before, and says so once.
    match spawn_host::InotifyWatch::new() {
        Ok(watch) => config.watch = Some(Arc::new(watch)),
        Err(error) => eprintln!(
            "spawn: {error}; every live execution's transcript and exit status are read on \
             every pass"
        ),
    }
    // A workspace builds against the deps store at SUPPLY_PA_DEPS
    // (`gate/scenarios/build`); the pane's engine runs the build, so it gets
    // the path. Unset, the store's default under $HOME stands.
    config.environment.extend(path_env(env_value));
    config.environment.extend(supply_pa_env(env_value));
    // Opt-in shared host toolchain build caches (issue #105): deterministic
    // non-secret subdirectories under the cache root with caller overrides preserved.
    config.environment.extend(shared_cache.env);
    // Isolate Claude Code configuration by default against host
    // `~/.claude/settings.json` drift (issue #79): run engines on the default
    // fleet-owned directory (bootstrapping auth-only keys noclobber from host
    // `~/.claude` once), unless an explicit path, ambient non-home
    // `CLAUDE_CONFIG_DIR`, or `SPAWN_CLAUDE_CONFIG_DIR=inherit|host` is set.
    match resolve_claude_config(env_value)? {
        ClaudeConfigResolution::Explicit(dir) => {
            config
                .environment
                .push(("CLAUDE_CONFIG_DIR".to_string(), dir));
        }
        ClaudeConfigResolution::DefaultManaged(dir) => {
            let host_claude = env_value("HOME")
                .as_deref()
                .and_then(clean_abs_dir)
                .map(|home| PathBuf::from(home.trim_end_matches('/')).join(".claude"));
            bootstrap_managed_claude_config(
                Path::new(&dir),
                host_claude.as_deref(),
                config.model_relay.is_some(),
            )?;
            config
                .environment
                .push(("CLAUDE_CONFIG_DIR".to_string(), dir));
        }
        ClaudeConfigResolution::InheritedEnv(_) | ClaudeConfigResolution::InheritHost => {}
    }
    // A worker's pane gets no database login: the Bridge reads what the
    // engine does from its files and screen. The supervisor's pane gets its
    // own login: it reads the fleet and commands workers through the
    // gateway, nothing more.
    // Without an owner password there is no supervisor login to hand out:
    // fatal on a supervised host, irrelevant elsewhere.
    let passfile = crate::config::pg_passfile();
    match spawn_postgres::role_url_with_passfile(
        &required_env("SPAWN_DATABASE_URL")?,
        crate::supervise::SUPERVISOR_PRINCIPAL,
        passfile.as_deref(),
    ) {
        Ok(url) => config.session_environment.push((
            supervise::SUPERVISOR_SESSION.to_string(),
            vec![
                ("SPAWN_DATABASE_URL".to_string(), url),
                ("SPAWN_GATEWAY".to_string(), "1".to_string()),
            ],
        )),
        Err(error) if crate::config::supervised() => return Err(error),
        Err(_) => {}
    }
    if let Some(fleet) = FleetTestDatabase::from_env(env_value, fleet_cluster_identity) {
        config.launch_environment = Some(Arc::new(fleet));
    }
    Ok(config)
}

fn fleet_cluster_identity(url: &str) -> Result<String, String> {
    spawn_postgres::cluster_identity_with_passfile(url, crate::config::pg_passfile().as_deref())
        .map_err(|error| error.to_string())
}

/// Zero-secret toolchain build cache env variables mapped to subdirectories under
/// the shared host cache root (`#105`).
pub(crate) const SHARED_BUILD_CACHE_VARS: &[(&str, &str)] = &[
    ("ZIG_GLOBAL_CACHE_DIR", "zig"),
    ("CCACHE_DIR", "ccache"),
    ("UV_CACHE_DIR", "uv"),
    ("SCCACHE_DIR", "sccache"),
    ("PIP_CACHE_DIR", "pip"),
    ("NPM_CONFIG_CACHE", "npm"),
    ("GOMODCACHE", "go-mod"),
    ("GOCACHE", "go-build"),
];

const SHARED_CACHE_BARE_SYSTEM_DIRS: &[&str] = &[
    "/",
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/home",
    "/lib",
    "/lib64",
    "/media",
    "/mnt",
    "/opt",
    "/proc",
    "/root",
    "/run",
    "/sbin",
    "/srv",
    "/sys",
    "/tmp",
    "/usr",
    "/usr/local",
    "/var",
    "/var/cache",
    "/var/lib",
    "/var/run",
    "/var/tmp",
];

const SHARED_CACHE_SENSITIVE_SUBTREES: &[&str] = &[
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/usr",
    "/run/keep",
    "/run/keep-test",
    "/var/run/keep",
    "/var/run/keep-test",
];

fn bridge_engine_view(
    lookup: &dyn Fn(&str) -> Option<String>,
    engines: &[(String, spawn_core::driver::EngineHome)],
    herdr_backend: bool,
    shared_cache_mount: Option<&Path>,
) -> (spawn_core::bridge::EngineViewPolicy, Option<String>) {
    engine_view_with(
        lookup,
        engines,
        |l| {
            spawn_host::BwrapView::new(
                "bwrap",
                view_config_for_backend_with_cache(l, herdr_backend, shared_cache_mount),
            )
            .map(|view| Arc::new(view) as Arc<dyn spawn_core::port::EngineView>)
        },
        |l| {
            spawn_host::ContainerView::new(view_config_for_backend_with_cache(
                l,
                herdr_backend,
                shared_cache_mount,
            ))
            .map(|view| Arc::new(view) as Arc<dyn spawn_core::port::EngineView>)
        },
    )
}

fn normalize_cache_path(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            normal.push(component.as_os_str());
        }
    }
    if normal.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normal
    }
}

fn reject_forbidden_cache_path(
    path: &Path,
    var_name: &str,
    home: Option<&str>,
) -> Result<(), String> {
    let text = path.to_string_lossy();
    if SHARED_CACHE_BARE_SYSTEM_DIRS.contains(&text.as_ref()) {
        return Err(format!(
            "{var_name} cannot target bare system directory {text:?}"
        ));
    }
    for prefix in SHARED_CACHE_SENSITIVE_SUBTREES {
        let prefix_path = Path::new(prefix);
        if path == prefix_path || path.starts_with(prefix_path) {
            return Err(format!(
                "{var_name} cannot target sensitive system directory {text:?}"
            ));
        }
    }
    if let Some(home_raw) = home.map(str::trim).filter(|raw| !raw.is_empty()) {
        let home_path = Path::new(home_raw);
        if home_path.is_absolute() {
            let home_norm = normalize_cache_path(home_path);
            if path == home_norm
                || std::fs::canonicalize(&home_norm)
                    .ok()
                    .is_some_and(|canon| path == canon)
            {
                return Err(format!(
                    "{var_name} cannot target $HOME directly ({text:?}); use a subdirectory"
                ));
            }
        }
    }
    Ok(())
}

fn validate_shared_build_cache_dir(
    raw: &str,
    var_name: &str,
    home: Option<&str>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(format!(
            "{var_name} must be a non-empty clean path, not {raw:?}"
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(format!(
            "{var_name} must be an absolute path, not {trimmed:?}"
        ));
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "{var_name} must not contain '..' segments, got {trimmed:?}"
        ));
    }
    let normalized = normalize_cache_path(path);
    reject_forbidden_cache_path(&normalized, var_name, home)?;
    if let Ok(canonical) = std::fs::canonicalize(&normalized) {
        reject_forbidden_cache_path(&canonical, var_name, home)?;
    }
    Ok(normalized)
}

fn parse_shared_cache_toggle(raw: Option<&str>) -> Result<Option<bool>, String> {
    let Some(trimmed) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    match trimmed.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        _ => Err(format!(
            "SPAWN_SHARED_BUILD_CACHES={trimmed:?} must be 1|true|yes|on or 0|false|no|off"
        )),
    }
}

/// Resolve opt-in shared host build cache directory (`SPAWN_SHARED_BUILD_CACHES`
/// / `SPAWN_SHARED_BUILD_CACHE_DIR`), returning `Ok(None)` when disabled by default
/// or explicitly turned off, or validating paths when enabled (`#105`).
pub(crate) fn resolve_shared_build_cache(
    lookup: &dyn Fn(&str) -> Option<String>,
    workspace_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let raw_toggle = lookup("SPAWN_SHARED_BUILD_CACHES");
    let toggle = parse_shared_cache_toggle(raw_toggle.as_deref())?;
    if toggle == Some(false) {
        return Ok(None);
    }
    let home = lookup("HOME");
    if let Some(dir) = lookup("SPAWN_SHARED_BUILD_CACHE_DIR")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return validate_shared_build_cache_dir(
            &dir,
            "SPAWN_SHARED_BUILD_CACHE_DIR",
            home.as_deref(),
        )
        .map(Some);
    }
    if toggle == Some(true) {
        let Some(ws) = workspace_root else {
            return Err(
                "SPAWN_SHARED_BUILD_CACHES=1 requires a workspace root (set --root / SPAWN_WORKSPACE_ROOT or SPAWN_SHARED_BUILD_CACHE_DIR)"
                    .to_string(),
            );
        };
        if !ws.is_absolute()
            || ws
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            || normalize_cache_path(ws) == Path::new("/")
        {
            return Err(format!(
                "SPAWN_SHARED_BUILD_CACHES requires a valid non-root workspace path, not {:?}",
                ws.display()
            ));
        }
        let default_dir = normalize_cache_path(ws).join(".caches");
        return validate_shared_build_cache_dir(
            &default_dir.display().to_string(),
            "SPAWN_SHARED_BUILD_CACHES",
            home.as_deref(),
        )
        .map(Some);
    }
    Ok(None)
}

/// Compute the 8 zero-secret build cache environment variables under `cache_root`,
/// preserving any non-empty caller-supplied single-tool override.
pub(crate) fn shared_build_cache_env(
    lookup: &dyn Fn(&str) -> Option<String>,
    cache_root: &Path,
) -> Vec<(String, String)> {
    let mut entries = Vec::with_capacity(SHARED_BUILD_CACHE_VARS.len());
    for (var, subdir) in SHARED_BUILD_CACHE_VARS {
        let value = lookup(var)
            .filter(|raw| !raw.trim().is_empty())
            .unwrap_or_else(|| cache_root.join(subdir).display().to_string());
        entries.push(((*var).to_string(), value));
    }
    entries
}

fn ensure_shared_build_cache_dirs(cache_root: &Path) -> Result<(), String> {
    std::fs::create_dir_all(cache_root).map_err(|error| {
        format!(
            "create shared build cache directory {}: {error}",
            cache_root.display()
        )
    })?;
    for (_, subdir) in SHARED_BUILD_CACHE_VARS {
        let dir = cache_root.join(subdir);
        std::fs::create_dir_all(&dir).map_err(|error| {
            format!(
                "create shared build cache subdirectory {}: {error}",
                dir.display()
            )
        })?;
    }
    Ok(())
}

fn apply_shared_build_cache_mount(cfg: &mut spawn_host::ViewConfig, cache_root: &Path) {
    let target_norm = normalize_cache_path(cache_root);
    let target_canon = std::fs::canonicalize(&target_norm).ok();
    if let Some(existing) = cfg.extra_mounts.iter_mut().find(|mount| {
        let mount_norm = normalize_cache_path(&mount.path);
        mount_norm == target_norm
            || target_canon.as_ref().is_some_and(|canon| {
                std::fs::canonicalize(&mount_norm).ok().as_ref() == Some(canon)
            })
    }) {
        existing.writable = true;
        return;
    }
    cfg.extra_mounts.push(spawn_host::ExtraMount {
        path: target_norm,
        writable: true,
    });
}

struct SharedBuildCachePlan {
    root: Option<PathBuf>,
    env: Vec<(String, String)>,
}

fn prepare_shared_build_caches(
    lookup: &dyn Fn(&str) -> Option<String>,
    workspace_root: &Path,
) -> Result<SharedBuildCachePlan, String> {
    let Some(cache_root) = resolve_shared_build_cache(lookup, Some(workspace_root))? else {
        return Ok(SharedBuildCachePlan {
            root: None,
            env: Vec::new(),
        });
    };
    ensure_shared_build_cache_dirs(&cache_root)?;
    let env = shared_build_cache_env(lookup, &cache_root);
    Ok(SharedBuildCachePlan {
        root: Some(cache_root),
        env,
    })
}

/// Forward a non-empty environment variable verbatim to engine panes.
fn passthrough_env(lookup: impl Fn(&str) -> Option<String>, name: &str) -> Vec<(String, String)> {
    lookup(name)
        .filter(|value| !value.is_empty())
        .map(|value| vec![(name.to_string(), value)])
        .unwrap_or_default()
}

/// The caller's `PATH` so engines keep toolchain and scenario wrapper directories
/// even when the terminal daemon spawns clean or login shells.
fn path_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    passthrough_env(lookup, "PATH")
}

/// The deps store's path for engines that build a tree's dependencies
/// (SUPPLY_PA_DEPS, `gate/scenarios/build`): a path, never a login, and only
/// what the integrator has.
fn supply_pa_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    passthrough_env(lookup, "SUPPLY_PA_DEPS")
}

/// The variable a test reads its database from.
const TEST_DATABASE: &str = "SPAWN_TEST_DATABASE_URL";

/// How a server's identity is read: [`spawn_postgres::cluster_identity_with_passfile`].
type Identity = fn(&str) -> Result<String, String>;

/// The fleet's own test server, which engines get as
/// `SPAWN_TEST_DATABASE_URL`: `SPAWN_FLEET_TEST_DATABASE_URL`
/// (`deploy/fleet-test-db.sh` sets one up), or none.
///
/// Never the gates' shared server (this process's own
/// `SPAWN_TEST_DATABASE_URL`) nor the live database: a worker's tests
/// there slow a gate's or touch the fleet's record. Fails closed, like the
/// gates' [`crate::gate::withhold_owners_cluster`]: an engine gets the URL
/// only once the fleet's server and every other one configured answer with
/// their identity (`system_identifier`) and the fleet's differs from each.
/// Until then every launch goes without it and checks again, so a fleet
/// server that comes up later is given from then on; the reason it is
/// withheld goes to the loop's output once per reason. Once given, it is
/// not checked again: the URLs do not change while the loop runs.
struct FleetTestDatabase {
    fleet: String,
    /// The servers it must not be: (variable, what it is, URL).
    others: Vec<(&'static str, &'static str, String)>,
    identity: Identity,
    state: std::sync::Mutex<FleetCheck>,
}

#[derive(Default)]
struct FleetCheck {
    given: bool,
    /// The last reason said, so a reason is said once.
    told: Option<String>,
}

impl std::fmt::Debug for FleetTestDatabase {
    // Never the URLs: they hold passwords.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FleetTestDatabase")
            .field(
                "others",
                &self
                    .others
                    .iter()
                    .map(|(name, ..)| *name)
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl FleetTestDatabase {
    /// The fleet's test server named in the environment `lookup` reads,
    /// or none when `SPAWN_FLEET_TEST_DATABASE_URL` is unset.
    fn from_env(lookup: impl Fn(&str) -> Option<String>, identity: Identity) -> Option<Self> {
        let fleet = lookup("SPAWN_FLEET_TEST_DATABASE_URL")?;
        let others = [
            (TEST_DATABASE, "the gates' shared test server"),
            ("SPAWN_DATABASE_URL", "the live database"),
        ]
        .into_iter()
        .filter_map(|(name, what)| lookup(name).map(|url| (name, what, url)))
        .collect();
        Some(Self {
            fleet,
            others,
            identity,
            state: std::sync::Mutex::new(FleetCheck::default()),
        })
    }

    /// Why the URL may not be given now, or nothing when it may.
    fn withheld(&self) -> Option<String> {
        if self.others.is_empty() {
            return Some(
                "SPAWN_DATABASE_URL is unset, so the fleet's test server cannot be told apart \
                 from the live one"
                    .to_string(),
            );
        }
        let fleet = match (self.identity)(&self.fleet) {
            Ok(fleet) => fleet,
            Err(error) => {
                return Some(format!(
                    "the fleet's test server has no readable identity: {error}"
                ));
            }
        };
        for (name, what, url) in &self.others {
            if *url == self.fleet {
                return Some(format!("SPAWN_FLEET_TEST_DATABASE_URL is {what} ({name})"));
            }
            match (self.identity)(url) {
                Ok(other) if other != fleet => {}
                Ok(_) => {
                    return Some(format!(
                        "SPAWN_FLEET_TEST_DATABASE_URL reaches {what} ({name})"
                    ));
                }
                Err(error) => {
                    return Some(format!("{what} ({name}) has no readable identity: {error}"));
                }
            }
        }
        None
    }
}

impl LaunchEnvironment for FleetTestDatabase {
    fn environment(&self) -> Vec<(String, String)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.given {
            match self.withheld() {
                None => {
                    state.given = true;
                    if state.told.take().is_some() {
                        eprintln!(
                            "bridge: the fleet's test server checks out; engines started from \
                             now on get SPAWN_TEST_DATABASE_URL"
                        );
                    }
                }
                Some(reason) => {
                    if state.told.as_ref() != Some(&reason) {
                        eprintln!(
                            "bridge: engines get no SPAWN_TEST_DATABASE_URL: {reason} \
                             (checked again at each launch)"
                        );
                        state.told = Some(reason);
                    }
                    return Vec::new();
                }
            }
        }
        vec![(TEST_DATABASE.to_string(), self.fleet.clone())]
    }
}

/// The model relay (`scripts/model-relay.py`) Claude Code engines reach
/// their models through: `SPAWN_MODEL_RELAY` (`http://127.0.0.1:8791` on a
/// host that runs `spawn-model-relay`; unset or `off` for none), with the
/// cheap profile's main model `SPAWN_CHEAP_MODEL` and every profile's small
/// model `SPAWN_SMALL_MODEL`. The default profile's main model
/// `SPAWN_DEFAULT_MODEL` and its slots `SPAWN_SONNET_MODEL`,
/// `SPAWN_OPUS_MODEL` and `SPAWN_SUBAGENT_MODEL` are each optional: unset
/// or empty keeps Claude Code's own (issue #79). Names only: the relay
/// holds the keys.
///
/// Opt-in, so a host or test without a relay never probes one, and a
/// configured relay that is down is a warning worth reading.
fn model_relay() -> Option<ModelRelay> {
    resolve_model_relay(env_value)
}

/// Returns `true` when an endpoint configuration value is intentionally disabled
/// (empty/whitespace, `"off"`, or `"stub"` case-insensitively).
fn is_disabled_endpoint(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("stub")
}

/// Startup preflight mode controlled by `SPAWN_MODEL_PREFLIGHT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelPreflightMode {
    /// Log actionable warnings and apply safe degradation when unreachable (default).
    Warn,
    /// Abort startup immediately when any configured endpoint fails health preflight.
    Strict,
    /// Skip startup health probes altogether.
    Off,
}

impl ModelPreflightMode {
    fn parse(raw: Option<&str>) -> (Self, Option<String>) {
        let trimmed = raw.map(str::trim).filter(|value| !value.is_empty());
        match trimmed.map(str::to_ascii_lowercase).as_deref() {
            None | Some("warn") => (Self::Warn, None),
            Some("strict") => (Self::Strict, None),
            Some("off") => (Self::Off, None),
            Some(_) => (
                Self::Warn,
                Some(format!(
                    "spawn: SPAWN_MODEL_PREFLIGHT={} is neither warn, strict, nor off: read as warn",
                    trimmed.unwrap_or_default()
                )),
            ),
        }
    }
}

/// Whether `SPAWN_CHEAP_MODEL` should safely fall back to the default/direct path when
/// `SPAWN_MODEL_RELAY` fails startup health preflight (`warn` mode).
/// The warning for an unreachable relay kept at startup because `ccr` is
/// enabled: `ccr` runs only through the relay, and cleared here it would
/// stay down until a restart while the capability probe saw it come back.
/// Kept, every start checks it again; Claude Code's default profile falls
/// back per start as it would.
fn kept_for_ccr(target: &str) -> String {
    format!(
        "spawn preflight warning: slot=model_relay action=keep_relay_for_ccr target={target} \
         hint=\"ccr is enabled (SPAWN_ENGINES) and runs only through the model relay; every \
         start checks it again\""
    )
}

/// The startup preflight of the model endpoints
/// ([`preflight_model_endpoints_with`]) and, with `ccr` enabled, of the
/// relay's CCR route ([`ccr_preflight`], the same health check the
/// capability probe and every `ccr` start make); its warnings printed, the
/// relay sessions get returned.
fn startup_model_preflight(
    relay: Option<ModelRelay>,
    judge_url: Option<&str>,
) -> Result<Option<ModelRelay>, String> {
    let preflight = preflight_model_endpoints_with(
        relay,
        judge_url,
        &env_value,
        &spawn_jev::probe_http_endpoint,
    )?;
    let ccr = ccr_preflight(
        preflight.model_relay.as_ref(),
        &env_value,
        &ModelRelay::ccr_ready,
    )?;
    for warning in preflight.warnings.iter().chain(&ccr) {
        eprintln!("{warning}");
    }
    Ok(preflight.model_relay)
}

/// With `ccr` enabled (`SPAWN_ENGINES`) and `SPAWN_MODEL_PREFLIGHT` not
/// `off`: whether the model relay serves `ccr`'s route, by `ready`
/// ([`ModelRelay::ccr_ready`]). Not ready, `strict` refuses to start and
/// `warn` returns the warning; the relay is named as `host:port` only.
fn ccr_preflight(
    relay: Option<&ModelRelay>,
    lookup: &dyn Fn(&str) -> Option<String>,
    ready: &dyn Fn(&ModelRelay) -> Result<(), String>,
) -> Result<Option<String>, String> {
    let (mode, _) = ModelPreflightMode::parse(lookup("SPAWN_MODEL_PREFLIGHT").as_deref());
    if mode == ModelPreflightMode::Off || !ccr_enabled(lookup) {
        return Ok(None);
    }
    let (target, why) = match relay {
        None => (
            "none".to_string(),
            "no model relay is configured".to_string(),
        ),
        Some(relay) => match ready(relay) {
            Ok(()) => return Ok(None),
            Err(why) => (spawn_jev::sanitize_endpoint_target(&relay.url), why),
        },
    };
    let message = format!(
        "spawn preflight: slot=ccr target={target} detail=\"{why}\" \
         hint=\"ccr runs only through the model relay's CCR route: run spawn-model-relay with \
         CCR_ANTHROPIC_URL and the CCR key (or remove ccr from SPAWN_ENGINES)\""
    );
    match mode {
        ModelPreflightMode::Strict => Err(format!(
            "model endpoint preflight failed (SPAWN_MODEL_PREFLIGHT=strict):\n{message}"
        )),
        _ => Ok(Some(message)),
    }
}

/// Whether `SPAWN_ENGINES` names `ccr`, which runs only through the model
/// relay.
fn ccr_enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    lookup("SPAWN_ENGINES").is_some_and(|named| {
        named
            .split(',')
            .any(|name| name.trim() == spawn_core::driver::CCR_ID)
    })
}

fn cheap_fallback_enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    !matches!(
        lookup("SPAWN_CHEAP_FALLBACK")
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("off" | "0" | "false" | "no" | "keep-relay")
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModelPreflightOutcome {
    model_relay: Option<ModelRelay>,
    cheap_fell_back_to_default: bool,
    fallback_target_model: Option<String>,
    warnings: Vec<String>,
}

/// [`model_relay`] over the environment `lookup` reads (an empty value,
/// `"off"`, or `"stub"` reads as unset).
pub(crate) fn resolve_model_relay(lookup: impl Fn(&str) -> Option<String>) -> Option<ModelRelay> {
    let value = |name: &str| {
        lookup(name)
            .map(|raw| raw.trim().to_string())
            .filter(|trimmed| !trimmed.is_empty())
    };
    let url = value("SPAWN_MODEL_RELAY").filter(|url| !is_disabled_endpoint(url))?;
    let or = |name: &str, fallback: &str| value(name).unwrap_or_else(|| fallback.to_string());
    Some(ModelRelay {
        url: url.trim_end_matches('/').to_string(),
        cheap_model: or("SPAWN_CHEAP_MODEL", "deepseek-flash"),
        small_model: or("SPAWN_SMALL_MODEL", "deepseek-flash"),
        default_model: value("SPAWN_DEFAULT_MODEL"),
        sonnet_model: value("SPAWN_SONNET_MODEL"),
        opus_model: value("SPAWN_OPUS_MODEL"),
        subagent_model: value("SPAWN_SUBAGENT_MODEL"),
    })
}

static CLAUDE_BOOTSTRAP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeConfigResolution {
    /// Explicit `SPAWN_CLAUDE_CONFIG_DIR=/abs/path`.
    Explicit(String),
    /// Default fleet-owned managed config dir outside workspaces
    /// (`$SPAWN_CLAUDE_DATA_DIR/config`, else `$XDG_STATE_HOME/spawn/claude-config`,
    /// else `$HOME/.local/state/spawn/claude-config`).
    DefaultManaged(String),
    /// Ambient non-home `CLAUDE_CONFIG_DIR` passed by an external harness or
    /// caller (preserved without override or bootstrap).
    InheritedEnv(String),
    /// Explicit opt-out (`SPAWN_CLAUDE_CONFIG_DIR=inherit|host`) or no resolvable
    /// home directory: uses `~/.claude`, `CLAUDE_CONFIG_DIR` not overridden.
    InheritHost,
}

fn clean_abs_dir(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let clean = trimmed.trim_end_matches('/');
    Some(if clean.is_empty() {
        "/".to_string()
    } else {
        clean.to_string()
    })
}

/// Resolve the Claude Code configuration directory (issue #79):
///
/// 1. `SPAWN_CLAUDE_CONFIG_DIR=inherit|host` (case-insensitive) -> [`ClaudeConfigResolution::InheritHost`]
/// 2. `SPAWN_CLAUDE_CONFIG_DIR=/abs/path` -> [`ClaudeConfigResolution::Explicit`]
///    (relative/`~` paths fail closed)
/// 3. Unset/empty `SPAWN_CLAUDE_CONFIG_DIR`:
///    - if ambient `CLAUDE_CONFIG_DIR` is a non-root absolute path distinct from
///      `$HOME/.claude` -> [`ClaudeConfigResolution::InheritedEnv`]
///    - else `$SPAWN_CLAUDE_DATA_DIR/config` -> `$XDG_STATE_HOME/spawn/claude-config`
///      -> `$HOME/.local/state/spawn/claude-config` ([`ClaudeConfigResolution::DefaultManaged`])
///    - else [`ClaudeConfigResolution::InheritHost`] when no base directory env is set.
pub(crate) fn resolve_claude_config(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<ClaudeConfigResolution, String> {
    if let Some(raw) = lookup("SPAWN_CLAUDE_CONFIG_DIR")
        && !raw.trim().is_empty()
    {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("inherit") || trimmed.eq_ignore_ascii_case("host") {
            return Ok(ClaudeConfigResolution::InheritHost);
        }
        return clean_abs_dir(trimmed)
            .map(ClaudeConfigResolution::Explicit)
            .ok_or_else(|| {
                format!("SPAWN_CLAUDE_CONFIG_DIR must be an absolute path (or inherit/host), not {raw:?}")
            });
    }

    let clean_home = lookup("HOME").as_deref().and_then(clean_abs_dir);
    if let Some(ambient) = lookup("CLAUDE_CONFIG_DIR")
        .as_deref()
        .and_then(clean_abs_dir)
    {
        let host_dot_claude = clean_home
            .as_deref()
            .is_some_and(|home| ambient == format!("{}/.claude", home.trim_end_matches('/')));
        if !host_dot_claude && ambient != "/" {
            return Ok(ClaudeConfigResolution::InheritedEnv(ambient));
        }
    }

    if let Some(data_dir) = lookup("SPAWN_CLAUDE_DATA_DIR")
        .as_deref()
        .and_then(clean_abs_dir)
        .filter(|dir| dir != "/")
    {
        return Ok(ClaudeConfigResolution::DefaultManaged(format!(
            "{data_dir}/config"
        )));
    }
    if let Some(state_home) = lookup("XDG_STATE_HOME")
        .as_deref()
        .and_then(clean_abs_dir)
        .filter(|dir| dir != "/")
    {
        return Ok(ClaudeConfigResolution::DefaultManaged(format!(
            "{state_home}/spawn/claude-config"
        )));
    }
    if let Some(home) = clean_home {
        return Ok(ClaudeConfigResolution::DefaultManaged(format!(
            "{}/.local/state/spawn/claude-config",
            home.trim_end_matches('/')
        )));
    }

    Ok(ClaudeConfigResolution::InheritHost)
}

/// The Claude Code directory engines run with instead of the user's own
/// `~/.claude` (issue #79): explicit `SPAWN_CLAUDE_CONFIG_DIR`, ambient
/// non-home `CLAUDE_CONFIG_DIR`, or the default fleet-owned isolated directory;
/// `None` only when explicitly inherited (`inherit`/`host`) or unresolvable.
pub(crate) fn claude_config_dir(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    Ok(match resolve_claude_config(lookup)? {
        ClaudeConfigResolution::Explicit(dir)
        | ClaudeConfigResolution::DefaultManaged(dir)
        | ClaudeConfigResolution::InheritedEnv(dir) => Some(dir),
        ClaudeConfigResolution::InheritHost => None,
    })
}

/// The engine environment [`resolve_claude_config`] injects as `CLAUDE_CONFIG_DIR`.
#[cfg(test)]
fn claude_config_env(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(String, String)>, String> {
    Ok(match resolve_claude_config(lookup)? {
        ClaudeConfigResolution::Explicit(dir) | ClaudeConfigResolution::DefaultManaged(dir) => {
            vec![("CLAUDE_CONFIG_DIR".to_string(), dir)]
        }
        ClaudeConfigResolution::InheritedEnv(_) | ClaudeConfigResolution::InheritHost => Vec::new(),
    })
}

fn sanitize_claude_settings_json(
    src: &serde_json::Value,
    relay_configured: bool,
) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(helper) = src.get("apiKeyHelper") {
        out.insert("apiKeyHelper".to_string(), helper.clone());
    }
    if let Some(src_env) = src.get("env").and_then(serde_json::Value::as_object) {
        let mut env = serde_json::Map::new();
        for key in ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"] {
            if let Some(val) = src_env.get(key) {
                env.insert(key.to_string(), val.clone());
            }
        }
        if !relay_configured && let Some(base_url) = src_env.get("ANTHROPIC_BASE_URL") {
            env.insert("ANTHROPIC_BASE_URL".to_string(), base_url.clone());
        }
        if !env.is_empty() {
            out.insert("env".to_string(), serde_json::Value::Object(env));
        }
    }
    serde_json::Value::Object(out)
}

fn ensure_dir_0700(dir: &Path, label: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "{label} {} exists and is not a real directory",
                    dir.display()
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|error| format!("create {label} {}: {error}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| format!("chmod {label} {}: {error}", dir.display()))?;
            Ok(())
        }
        Err(error) => Err(format!("inspect {label} {}: {error}", dir.display())),
    }
}

fn write_file_atomic_noclobber_0600(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    match std::fs::symlink_metadata(dst) {
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("inspect {}: {error}", dst.display())),
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", dst.display()))?;
    let (tmp_path, mut tmp_file) = loop {
        let seq = CLAUDE_BOOTSTRAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".bootstrap-{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(format!(
                    "create temporary bootstrap file {}: {error}",
                    candidate.display()
                ));
            }
        }
    };
    let write_res = tmp_file.write_all(bytes);
    drop(tmp_file);
    if let Err(error) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write {}: {error}", dst.display()));
    }
    if let Err(error) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("chmod {}: {error}", dst.display()));
    }
    let link_res = std::fs::hard_link(&tmp_path, dst);
    let _ = std::fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("publish {}: {error}", dst.display())),
    }
}

/// One-time noclobber bootstrap for the default managed `CLAUDE_CONFIG_DIR`:
/// creates `managed_dir` (`0700`), extracts only authentication keys from host
/// `settings.json` (never model slots or plugins, and never `ANTHROPIC_BASE_URL`
/// when `relay_configured` is true), and noclobber-copies `.credentials.json`
/// (`0600`). Never logs or prints file contents or auth values. It also
/// noclobber-writes `.claude.json` containing exactly
/// `{"hasCompletedOnboarding":true,"theme":"dark"}` (mode `0600`) before the
/// host-dir early return, so a fresh managed config starts with onboarding
/// done and never blocks on the first-run theme picker, while an existing
/// `.claude.json` stays byte-identical because Claude Code owns it once it
/// exists.
fn bootstrap_managed_claude_config(
    managed_dir: &Path,
    host_claude_dir: Option<&Path>,
    relay_configured: bool,
) -> Result<(), String> {
    ensure_dir_0700(managed_dir, "managed Claude config directory")?;
    // The onboarding marker is not auth: it is needed with or without a host
    // dir, and the noclobber writer leaves any existing `.claude.json` alone.
    let dst_claude_json = managed_dir.join(".claude.json");
    write_file_atomic_noclobber_0600(
        &dst_claude_json,
        b"{\"hasCompletedOnboarding\":true,\"theme\":\"dark\"}\n",
    )?;
    let Some(host_dir) = host_claude_dir else {
        return Ok(());
    };

    let dst_settings = managed_dir.join("settings.json");
    if std::fs::symlink_metadata(&dst_settings)
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        let src_settings = host_dir.join("settings.json");
        if std::fs::metadata(&src_settings).is_ok_and(|meta| meta.is_file()) {
            let raw = std::fs::read_to_string(&src_settings)
                .map_err(|error| format!("read {}: {error}", src_settings.display()))?;
            let parsed: serde_json::Value = serde_json::from_str(&raw)
                .map_err(|_| format!("parse {} as JSON failed", src_settings.display()))?;
            let sanitized = sanitize_claude_settings_json(&parsed, relay_configured);
            let mut bytes = serde_json::to_vec_pretty(&sanitized)
                .map_err(|error| format!("encode {}: {error}", dst_settings.display()))?;
            bytes.push(b'\n');
            write_file_atomic_noclobber_0600(&dst_settings, &bytes)?;
        }
    }

    let dst_creds = managed_dir.join(".credentials.json");
    if std::fs::symlink_metadata(&dst_creds)
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
    {
        let src_creds = host_dir.join(".credentials.json");
        if std::fs::metadata(&src_creds).is_ok_and(|meta| meta.is_file()) {
            let bytes = std::fs::read(&src_creds)
                .map_err(|error| format!("read {}: {error}", src_creds.display()))?;
            write_file_atomic_noclobber_0600(&dst_creds, &bytes)?;
        }
    }

    Ok(())
}

/// The engines this host runs besides Claude Code, and where each lives:
/// `SPAWN_ENGINES`, a comma-separated list of registered engines
/// (`claude`, `agy`), `claude` alone when unset, so that landing an engine
/// enables nothing until the owner names it. agy's home is `SPAWN_AGY_HOME`
/// (else `$HOME/.gemini/antigravity-cli`), its program `SPAWN_AGY_PROGRAM`
/// (else `agy`) and its model `SPAWN_AGY_MODEL` (unset, a start of agy is
/// refused: agy left to pick falls back to its costliest model). `ccr`
/// (Claude Code on Seed Serving) runs `SPAWN_CCR_PROGRAM` (else
/// `SPAWN_CLAUDE_PROGRAM`, else `claude`), writes Claude Code's
/// transcripts (its projects directory, `SPAWN_CLAUDE_CONFIG_DIR`'s when
/// isolated) and runs the start's model label, else `SPAWN_CCR_MODEL`. An
/// unknown name stops `spawn loop`, said.
pub(crate) fn engines(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(String, spawn_core::driver::EngineHome)>, String> {
    engines_for(lookup, true)
}

fn engines_for(
    lookup: impl Fn(&str) -> Option<String>,
    herdr_backend: bool,
) -> Result<Vec<(String, spawn_core::driver::EngineHome)>, String> {
    let named = lookup("SPAWN_ENGINES").unwrap_or_else(|| spawn_core::driver::DEFAULT.to_string());
    let mut engines = Vec::new();
    for name in named
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        if spawn_core::driver::driver(name).is_none() {
            let known: Vec<&str> = spawn_core::driver::drivers()
                .iter()
                .map(|driver| driver.id())
                .collect();
            return Err(format!(
                "SPAWN_ENGINES names {name}, which is no engine: the engines are {}",
                known.join(", ")
            ));
        }
        if name == spawn_core::driver::DEFAULT || engines.iter().any(|(known, _)| known == name) {
            continue;
        }
        let engine_home = if name == spawn_core::driver::CCR_ID {
            ccr_home(&lookup)?
        } else if name == spawn_core::driver::CODEX_ID {
            let codex_home = lookup("SPAWN_CODEX_HOME").unwrap_or_else(|| {
                let user = lookup("HOME").unwrap_or_else(|| "/root".to_string());
                format!(
                    "{}/{}",
                    user.trim_end_matches('/'),
                    spawn_core::driver::CODEX_HOME
                )
            });
            spawn_core::driver::EngineHome {
                program: lookup("SPAWN_CODEX_PROGRAM").unwrap_or_else(|| "codex".to_string()),
                sessions: codex_home,
                model: lookup("SPAWN_CODEX_MODEL"),
                data_dir: None,
                isolate_brain: false,
            }
        } else {
            let home = lookup("SPAWN_AGY_HOME").unwrap_or_else(|| {
                let user = lookup("HOME").unwrap_or_else(|| "/root".to_string());
                format!(
                    "{}/{}",
                    user.trim_end_matches('/'),
                    spawn_core::driver::AGY_HOME
                )
            });
            let data_dir = match lookup("SPAWN_AGY_DATA_DIR") {
                Some(dir) if !dir.trim().is_empty() => {
                    let trimmed = dir.trim();
                    if !trimmed.starts_with('/') {
                        return Err(format!(
                            "SPAWN_AGY_DATA_DIR must be an absolute path, not {dir:?}"
                        ));
                    }
                    let cleaned = trimmed.trim_end_matches('/');
                    Some(if cleaned.is_empty() {
                        trimmed.to_string()
                    } else {
                        cleaned.to_string()
                    })
                }
                _ => None,
            };
            let isolate_brain = herdr_backend
                && data_dir.is_some()
                && matches!(
                    lookup("SPAWN_AGY_ISOLATE_BRAIN")
                        .as_deref()
                        .map(str::trim)
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("1" | "true" | "yes" | "on")
                );
            spawn_core::driver::EngineHome {
                program: lookup("SPAWN_AGY_PROGRAM").unwrap_or_else(|| "agy".to_string()),
                sessions: home,
                model: lookup("SPAWN_AGY_MODEL"),
                data_dir,
                isolate_brain,
            }
        };
        engines.push((name.to_string(), engine_home));
    }
    Ok(engines)
}

/// Where `ccr` (Claude Code on Seed Serving) lives: Claude Code's program
/// unless `SPAWN_CCR_PROGRAM` names another, Claude Code's transcripts (in
/// the same configuration directory as Claude Code's own engines), and the
/// host's label for it (`SPAWN_CCR_MODEL`, blank for none; one that is no
/// Seed Serving label stops `spawn loop`, said, since it would reach another
/// provider through the relay).
fn ccr_home(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<spawn_core::driver::EngineHome, String> {
    let model = lookup("SPAWN_CCR_MODEL")
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty());
    if let Some(model) = model
        .as_deref()
        .filter(|model| !spawn_core::driver::is_ccr_model_label(model))
    {
        return Err(format!(
            "SPAWN_CCR_MODEL names {model:?}, which is no Seed Serving model label ({}…)",
            spawn_core::driver::CCR_MODEL_PREFIXES.join("…, ")
        ));
    }
    Ok(spawn_core::driver::EngineHome {
        program: lookup("SPAWN_CCR_PROGRAM")
            .or_else(|| lookup("SPAWN_CLAUDE_PROGRAM"))
            .unwrap_or_else(|| "claude".to_string()),
        sessions: resolve_claude_projects(&lookup),
        model,
        data_dir: None,
        isolate_brain: false,
    })
}

/// The filesystem view policy (`SPAWN_ENGINE_VIEW`) for the engines
/// `enabled`, and one line to say, if any.
///
/// - `required` (also unset or empty, the default): an engine with no deny
///   rules of its own ([`spawn_core::driver::Guard::Sandbox`], agy) runs
///   only inside the view `make` builds (`bwrap`, checked to work on this
///   host). When it cannot be built, such an engine is refused
///   (`engine_unavailable`) and Claude Code runs on unaffected. The view
///   is built only when such an engine is enabled: a Claude-only host
///   (the default) never runs `bwrap`.
/// - `off`: the owner's explicit choice, such an engine runs with no view,
///   as before N6; said once.
/// - Anything else: read as `required` (the safe side), said once, as an
///   invalid `SPAWN_AUTO_APPROVE` is read as its default.
pub(crate) fn engine_view(
    lookup: &dyn Fn(&str) -> Option<String>,
    enabled: &[(String, spawn_core::driver::EngineHome)],
    make: impl FnOnce(
        &dyn Fn(&str) -> Option<String>,
    ) -> Result<Arc<dyn spawn_core::port::EngineView>, String>,
) -> (spawn_core::bridge::EngineViewPolicy, Option<String>) {
    engine_view_with(lookup, enabled, make, |l| {
        spawn_host::ContainerView::new(spawn_host::ViewConfig::from_env(l))
            .map(|view| Arc::new(view) as Arc<dyn spawn_core::port::EngineView>)
    })
}

/// Whether Claude Code runs inside the host filesystem view (`SPAWN_CLAUDE_SANDBOX=1`).
pub(crate) fn claude_sandbox_enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    matches!(
        lookup("SPAWN_CLAUDE_SANDBOX")
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

pub(crate) fn engine_view_with(
    lookup: &dyn Fn(&str) -> Option<String>,
    enabled: &[(String, spawn_core::driver::EngineHome)],
    make: impl FnOnce(
        &dyn Fn(&str) -> Option<String>,
    ) -> Result<Arc<dyn spawn_core::port::EngineView>, String>,
    make_container: impl FnOnce(
        &dyn Fn(&str) -> Option<String>,
    ) -> Result<Arc<dyn spawn_core::port::EngineView>, String>,
) -> (spawn_core::bridge::EngineViewPolicy, Option<String>) {
    use spawn_core::bridge::EngineViewPolicy;
    let claude_sandbox = claude_sandbox_enabled(lookup);
    let value = lookup("SPAWN_ENGINE_VIEW");
    let trimmed = value.as_deref().map(str::trim);
    let container_mode = trimmed == Some("container");
    let mut said = match trimmed {
        None | Some("" | "required" | "container") => None,
        Some("off") => {
            return (
                EngineViewPolicy::Off,
                Some(
                    "spawn: SPAWN_ENGINE_VIEW=off: engines with no deny rules of their own run \
                     with no filesystem view, and can read whatever this user can"
                        .to_string(),
                ),
            );
        }
        Some(other) => Some(format!(
            "spawn: SPAWN_ENGINE_VIEW={other} is neither required, container, nor off: read as required"
        )),
    };
    let mut sandboxed: Vec<&str> = enabled
        .iter()
        .filter(|(id, _)| {
            spawn_core::driver::driver(id)
                .is_some_and(|driver| driver.traits().guard == spawn_core::driver::Guard::Sandbox)
        })
        .map(|(id, _)| id.as_str())
        .collect();
    if claude_sandbox && !sandboxed.contains(&spawn_core::driver::DEFAULT) {
        sandboxed.push(spawn_core::driver::DEFAULT);
    }
    // Claude Code on Seed Serving (`ccr`) is Claude Code: sandboxed with it.
    if claude_sandbox
        && enabled
            .iter()
            .any(|(id, _)| id == spawn_core::driver::CCR_ID)
        && !sandboxed.contains(&spawn_core::driver::CCR_ID)
    {
        sandboxed.push(spawn_core::driver::CCR_ID);
    }
    if sandboxed.is_empty() {
        return (
            EngineViewPolicy::Required(Err(
                "no enabled engine needs one, so none was made".to_string()
            )),
            said,
        );
    }
    let view = match make(lookup) {
        Ok(view) => Ok(view),
        Err(why) if container_mode && spawn_host::container::is_container_namespace_block(&why) => {
            match make_container(lookup) {
                Ok(container_view) => {
                    let note = format!(
                        "spawn: bwrap blocked by outer container ({why}); falling back to \
                         container view (no inner mount isolation) for {}",
                        sandboxed.join(", ")
                    );
                    said = Some(said.map_or(note.clone(), |before| format!("{before}\n{note}")));
                    Ok(container_view)
                }
                Err(container_err) => Err(format!("{why}; {container_err}")),
            }
        }
        Err(why) => Err(why),
    };
    if let Err(why) = &view {
        let suffix = if sandboxed.contains(&spawn_core::driver::DEFAULT) {
            ""
        } else {
            "; Claude Code is unaffected"
        };
        let line = format!(
            "spawn: no filesystem view on this host ({why}): {} will not start \
             (engine_unavailable){suffix}",
            sandboxed.join(", ")
        );
        said = Some(said.map_or(line.clone(), |before| format!("{before}\n{line}")));
    }
    (EngineViewPolicy::Required(view), said)
}

/// Claude Code's transcript directory, which is where the Bridge reads it.
pub(crate) fn claude_projects() -> String {
    resolve_claude_projects(env_value)
}

/// [`claude_projects`] over the environment `lookup` reads:
/// `SPAWN_CLAUDE_PROJECTS` always wins; else the resolved directory's
/// `projects` subdirectory (`$SPAWN_CLAUDE_CONFIG_DIR`, ambient
/// `$CLAUDE_CONFIG_DIR`, or the default managed isolated directory), else
/// `$HOME/.claude/projects` when `inherit`/`host` is set.
fn resolve_claude_projects(lookup: impl Fn(&str) -> Option<String>) -> String {
    if let Some(projects) = lookup("SPAWN_CLAUDE_PROJECTS") {
        return projects;
    }
    // An invalid SPAWN_CLAUDE_CONFIG_DIR stops `spawn loop` (`bridge_config_for`);
    // a reader here falls back to `~/.claude/projects`.
    if let Ok(Some(dir)) = claude_config_dir(&lookup) {
        return format!("{}/projects", dir.trim_end_matches('/'));
    }
    let home = lookup("HOME").unwrap_or_else(|| "/root".to_string());
    format!("{}/.claude/projects", home.trim_end_matches('/'))
}

/// Resolve the configured judge endpoint URL from `--judge-url` or
/// `SPAWN_JUDGE_URL`, returning `None` when unset, empty, `"off"`, or `"stub"`.
fn resolve_judge_url(flags: &Flags, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    flags
        .get("judge-url")
        .or_else(|| lookup("SPAWN_JUDGE_URL"))
        .map(|raw| raw.trim().to_string())
        .filter(|url| !is_disabled_endpoint(url))
}

/// Probe explicitly configured `model_relay` and `judge` endpoints at startup.
///
/// Honors `SPAWN_MODEL_PREFLIGHT=warn|strict|off` (default `warn`), logs/returns
/// only sanitized `host:port` or `unix://<socket>` targets without credentials
/// or query strings, and safely clears an unreachable `model_relay` so
/// `SPAWN_CHEAP_MODEL` falls back to the main/direct model path instead of
/// wedging sessions on startup.
fn preflight_model_endpoints_with(
    relay: Option<ModelRelay>,
    judge_url: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
    probe: &dyn Fn(&str, std::time::Duration) -> spawn_jev::EndpointHealth,
) -> Result<ModelPreflightOutcome, String> {
    let raw_mode = lookup("SPAWN_MODEL_PREFLIGHT");
    let (mode, mode_notice) = ModelPreflightMode::parse(raw_mode.as_deref());
    let mut warnings = Vec::new();
    if let Some(notice) = mode_notice {
        warnings.push(notice);
    }

    if mode == ModelPreflightMode::Off {
        return Ok(ModelPreflightOutcome {
            model_relay: relay,
            cheap_fell_back_to_default: false,
            fallback_target_model: None,
            warnings,
        });
    }

    let mut effective_relay = relay;
    let mut cheap_fell_back_to_default = false;
    let mut fallback_target_model = None;
    let mut strict_errors = Vec::new();

    if let Some(relay_cfg) = effective_relay.clone() {
        let health = probe(&relay_cfg.url, spawn_jev::DEFAULT_PROBE_TIMEOUT);
        if !health.status.is_ok() {
            let detail = health.detail.as_deref().unwrap_or("endpoint unreachable");
            let msg = format!(
                "spawn preflight: slot=model_relay target={} status={} latency_ms={} detail=\"{}\" \
                 hint=\"verify spawn-model-relay is running (or set SPAWN_MODEL_RELAY=off / SPAWN_MODEL_PREFLIGHT=off)\"",
                health.target,
                health.status.as_str(),
                health.latency_ms,
                detail,
            );
            match mode {
                ModelPreflightMode::Strict => strict_errors.push(msg),
                ModelPreflightMode::Warn => {
                    warnings.push(msg);
                    if ccr_enabled(lookup) {
                        warnings.push(kept_for_ccr(&health.target));
                    } else if cheap_fallback_enabled(lookup) {
                        let fallback_display = relay_cfg
                            .default_model
                            .clone()
                            .unwrap_or_else(|| "claude-default".to_string());
                        fallback_target_model.clone_from(&relay_cfg.default_model);
                        cheap_fell_back_to_default = true;
                        effective_relay = None;
                        warnings.push(format!(
                            "spawn preflight warning: slot=model_relay action=cheap_fallback_to_default \
                             cheap_model={} fallback_model={} target={} \
                             hint=\"unreachable model relay cleared at startup so sessions fall back to the direct/default path (set SPAWN_CHEAP_FALLBACK=off to keep relay or SPAWN_MODEL_PREFLIGHT=strict to abort)\"",
                            relay_cfg.cheap_model,
                            fallback_display,
                            health.target,
                        ));
                    }
                }
                ModelPreflightMode::Off => {}
            }
        }
    }

    if let Some(url) = judge_url
        .map(str::trim)
        .filter(|u| !is_disabled_endpoint(u))
    {
        let health = probe(url, spawn_jev::DEFAULT_PROBE_TIMEOUT);
        if !health.status.is_ok() {
            let detail = health.detail.as_deref().unwrap_or("endpoint unreachable");
            let msg = format!(
                "spawn preflight: slot=judge target={} status={} latency_ms={} detail=\"{}\" \
                 hint=\"verify spawn-jev-relay is running (or set SPAWN_JUDGE_URL=off to rely on deterministic Observer rules)\"",
                health.target,
                health.status.as_str(),
                health.latency_ms,
                detail,
            );
            match mode {
                ModelPreflightMode::Strict => strict_errors.push(msg),
                ModelPreflightMode::Warn => warnings.push(msg),
                ModelPreflightMode::Off => {}
            }
        }
    }

    if !strict_errors.is_empty() {
        return Err(format!(
            "model endpoint preflight failed (SPAWN_MODEL_PREFLIGHT=strict):\n{}",
            strict_errors.join("\n")
        ));
    }

    Ok(ModelPreflightOutcome {
        model_relay: effective_relay,
        cheap_fell_back_to_default,
        fallback_target_model,
        warnings,
    })
}

/// The model judge at `--judge-url` or `SPAWN_JUDGE_URL`. Without one the
/// Observer judges by the rules alone, and a case they cannot settle asks
/// for attention.
fn judge(flags: &Flags) -> Option<Arc<dyn StateJudge>> {
    let url = resolve_judge_url(flags, env_value)?;
    let mut config = JevConfig::new(&url);
    if let Some(model) = env_value("SPAWN_JUDGE_MODEL").filter(|m| !m.trim().is_empty()) {
        config.model = model;
    }
    Some(Arc::new(JevJudge::new(config)))
}

#[cfg(test)]
mod tests {
    use super::{
        FleetTestDatabase, auto_trust, claude_config_env, engine_view, engines, engines_for,
        path_env, resolve_claude_projects, resolve_model_relay, supply_pa_env,
    };
    use std::sync::Arc;

    /// `SPAWN_AUTO_APPROVE=off` turns the Bridge's startup trust answer off;
    /// unset, `startup` and `all` keep it.
    #[test]
    fn only_auto_approve_off_turns_the_startup_trust_answer_off() {
        use crate::resolve::Mode;
        for (value, answers) in [
            (None, true),
            (Some("startup"), true),
            (Some("all"), true),
            (Some("off"), false),
        ] {
            let mode = Mode::parse(value).expect("mode");
            assert_eq!(auto_trust(mode), answers, "{value:?}");
        }
        assert!(
            spawn_core::bridge::BridgeConfig::new("w").auto_trust,
            "on by default"
        );
    }
    use spawn_core::bridge::LaunchEnvironment;

    fn environment(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn on_the_host_the_transcripts_follow_default_isolation_or_explicit_inherit() {
        let host = environment(&[("HOME", "/home/owner")]);
        assert_eq!(
            resolve_claude_projects(&host),
            "/home/owner/.local/state/spawn/claude-config/projects"
        );
        let inherit = environment(&[
            ("HOME", "/home/owner"),
            ("SPAWN_CLAUDE_CONFIG_DIR", "inherit"),
        ]);
        assert_eq!(
            resolve_claude_projects(&inherit),
            "/home/owner/.claude/projects"
        );
        let configured = environment(&[("HOME", "/home/owner"), ("CLAUDE_CONFIG_DIR", "/cc")]);
        assert_eq!(resolve_claude_projects(configured), "/cc/projects");
    }

    #[test]
    fn a_deps_store_reaches_the_pane_and_nothing_else_does() {
        let store = environment(&[(
            "SUPPLY_PA_DEPS",
            "/home/o/.local/share/spawn-rsi/deps/supply-pa/current",
        )]);
        assert_eq!(
            supply_pa_env(store),
            [(
                "SUPPLY_PA_DEPS".to_string(),
                "/home/o/.local/share/spawn-rsi/deps/supply-pa/current".to_string()
            )]
        );
        assert!(supply_pa_env(environment(&[("SUPPLY_PA_DEPS", "")])).is_empty());
        assert!(supply_pa_env(environment(&[])).is_empty());
        assert_eq!(
            path_env(environment(&[("PATH", "/work/bin:/usr/bin")])),
            [("PATH".to_string(), "/work/bin:/usr/bin".to_string())]
        );
        assert!(path_env(environment(&[("PATH", "")])).is_empty());
        assert!(path_env(environment(&[])).is_empty());
    }

    #[test]
    fn an_explicit_transcript_directory_wins() {
        let explicit = environment(&[
            ("HOME", "/home/owner"),
            ("CLAUDE_CONFIG_DIR", "/cc"),
            ("SPAWN_CLAUDE_PROJECTS", "/mnt/transcripts"),
        ]);
        assert_eq!(resolve_claude_projects(&explicit), "/mnt/transcripts");
    }

    #[test]
    fn the_engines_own_claude_directory_comes_before_claude_s_own() {
        let dedicated = environment(&[
            ("HOME", "/home/owner"),
            ("CLAUDE_CONFIG_DIR", "/cc"),
            ("SPAWN_CLAUDE_CONFIG_DIR", "/data/fleet-claude/"),
        ]);
        assert_eq!(
            resolve_claude_projects(&dedicated),
            "/data/fleet-claude/projects"
        );
        let explicit = environment(&[
            ("SPAWN_CLAUDE_CONFIG_DIR", "/data/fleet-claude"),
            ("SPAWN_CLAUDE_PROJECTS", "/mnt/transcripts"),
        ]);
        assert_eq!(resolve_claude_projects(&explicit), "/mnt/transcripts");
        let empty = environment(&[
            ("HOME", "/home/owner"),
            ("CLAUDE_CONFIG_DIR", "/cc"),
            ("SPAWN_CLAUDE_CONFIG_DIR", ""),
        ]);
        assert_eq!(resolve_claude_projects(&empty), "/cc/projects");
        let default_isolated =
            environment(&[("HOME", "/home/owner"), ("SPAWN_CLAUDE_CONFIG_DIR", "  ")]);
        assert_eq!(
            resolve_claude_projects(&default_isolated),
            "/home/owner/.local/state/spawn/claude-config/projects"
        );
        let inherit_overrides_ambient = environment(&[
            ("HOME", "/home/owner"),
            ("CLAUDE_CONFIG_DIR", "/cc"),
            ("SPAWN_CLAUDE_CONFIG_DIR", "HOST"),
        ]);
        assert_eq!(
            resolve_claude_projects(&inherit_overrides_ambient),
            "/home/owner/.claude/projects"
        );
    }

    /// Issue #79: engines are isolated into a fleet-owned `CLAUDE_CONFIG_DIR`
    /// by default (`SPAWN_CLAUDE_CONFIG_DIR` -> ambient non-home
    /// `CLAUDE_CONFIG_DIR` preserved -> `$SPAWN_CLAUDE_DATA_DIR/config` ->
    /// `$XDG_STATE_HOME/spawn/claude-config` ->
    /// `$HOME/.local/state/spawn/claude-config`).
    /// `SPAWN_CLAUDE_CONFIG_DIR=inherit|host` opts out to host `~/.claude`.
    #[test]
    fn engines_get_default_isolated_claude_directory_with_inherit_opt_out() {
        assert_eq!(
            claude_config_env(environment(&[(
                "SPAWN_CLAUDE_CONFIG_DIR",
                "/data/fleet-claude/"
            )])),
            Ok(vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                "/data/fleet-claude".to_string()
            )])
        );
        assert_eq!(
            claude_config_env(environment(&[("HOME", "/home/owner")])),
            Ok(vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                "/home/owner/.local/state/spawn/claude-config".to_string()
            )])
        );
        assert_eq!(
            claude_config_env(environment(&[
                ("HOME", "/home/owner"),
                ("XDG_STATE_HOME", "/var/lib/state/"),
                ("SPAWN_CLAUDE_CONFIG_DIR", ""),
            ])),
            Ok(vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                "/var/lib/state/spawn/claude-config".to_string()
            )])
        );
        assert_eq!(
            claude_config_env(environment(&[
                ("HOME", "/home/owner"),
                ("XDG_STATE_HOME", "/var/lib/state"),
                ("SPAWN_CLAUDE_DATA_DIR", "/srv/claude-data/"),
            ])),
            Ok(vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                "/srv/claude-data/config".to_string()
            )])
        );
        // Ambient CLAUDE_CONFIG_DIR pointing at host ~/.claude does not bypass default isolation.
        assert_eq!(
            claude_config_env(environment(&[
                ("HOME", "/home/owner"),
                ("CLAUDE_CONFIG_DIR", "/home/owner/.claude/"),
            ])),
            Ok(vec![(
                "CLAUDE_CONFIG_DIR".to_string(),
                "/home/owner/.local/state/spawn/claude-config".to_string()
            )])
        );
        // Ambient non-home CLAUDE_CONFIG_DIR (e.g. external test harness) is preserved.
        assert_eq!(
            claude_config_env(environment(&[("CLAUDE_CONFIG_DIR", "/cc")])),
            Ok(Vec::new())
        );
        // Explicit opt-out (`inherit` or `host`, case-insensitive) leaves CLAUDE_CONFIG_DIR unset.
        for opt_out in ["inherit", "INHERIT", "host", " Host "] {
            assert_eq!(
                claude_config_env(environment(&[
                    ("HOME", "/home/owner"),
                    ("SPAWN_CLAUDE_CONFIG_DIR", opt_out),
                ])),
                Ok(Vec::new()),
                "{opt_out}"
            );
        }
        assert_eq!(claude_config_env(environment(&[])), Ok(Vec::new()));
    }

    #[test]
    fn bootstrap_managed_claude_config_sanitizes_auth_once_and_never_clobbers() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!("spawn-b1-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let host_claude = base.join("host/.claude");
        std::fs::create_dir_all(&host_claude).expect("host dir");
        std::fs::write(
            host_claude.join("settings.json"),
            r#"{
  "model": "kimi-k3-1-pro",
  "enabledPlugins": { "foo": true },
  "apiKeyHelper": "/usr/local/bin/helper",
  "env": {
    "ANTHROPIC_AUTH_TOKEN": "tok-synth-1",
    "ANTHROPIC_API_KEY": "key-synth-2",
    "ANTHROPIC_BASE_URL": "https://host-custom.example/api",
    "ANTHROPIC_MODEL": "kimi-k3-1-pro",
    "ANTHROPIC_DEFAULT_OPUS_MODEL": "kimi-k3-1-pro",
    "ANTHROPIC_DEFAULT_SONNET_MODEL": "kimi-k3-1-pro",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "kimi-k3-1-pro",
    "ANTHROPIC_SMALL_FAST_MODEL": "kimi-k3-1-pro",
    "CLAUDE_CODE_SUBAGENT_MODEL": "kimi-k3-1-pro",
    "UNRELATED_ENV": "drop-me"
  }
}"#,
        )
        .expect("write host settings");
        std::fs::write(
            host_claude.join(".credentials.json"),
            r#"{"oauth":"cred-1"}"#,
        )
        .expect("write host creds");

        // Case 1: relay configured -> drops ANTHROPIC_BASE_URL, keeps auth keys only.
        let managed_relay = base.join("managed-relay");
        super::bootstrap_managed_claude_config(&managed_relay, Some(&host_claude), true)
            .expect("bootstrap relay");
        assert_eq!(
            std::fs::metadata(&managed_relay)
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let settings_meta =
            std::fs::metadata(managed_relay.join("settings.json")).expect("settings meta");
        assert_eq!(settings_meta.permissions().mode() & 0o777, 0o600);
        let creds_meta =
            std::fs::metadata(managed_relay.join(".credentials.json")).expect("creds meta");
        assert_eq!(creds_meta.permissions().mode() & 0o777, 0o600);

        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(managed_relay.join("settings.json")).expect("read managed"),
        )
        .expect("parse managed");
        assert!(parsed.get("model").is_none(), "{parsed}");
        assert!(parsed.get("enabledPlugins").is_none(), "{parsed}");
        assert_eq!(parsed["apiKeyHelper"], "/usr/local/bin/helper");
        let env_obj = parsed["env"].as_object().expect("env object");
        assert_eq!(env_obj["ANTHROPIC_AUTH_TOKEN"], "tok-synth-1");
        assert_eq!(env_obj["ANTHROPIC_API_KEY"], "key-synth-2");
        for forbidden in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
            "UNRELATED_ENV",
        ] {
            assert!(!env_obj.contains_key(forbidden), "{forbidden}: {parsed}");
        }

        // Noclobber: host drift must NOT overwrite existing managed settings or creds.
        std::fs::write(
            host_claude.join("settings.json"),
            r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"CHANGED"}}"#,
        )
        .expect("mutate host settings");
        std::fs::write(
            host_claude.join(".credentials.json"),
            r#"{"oauth":"CHANGED"}"#,
        )
        .expect("mutate host creds");
        super::bootstrap_managed_claude_config(&managed_relay, Some(&host_claude), true)
            .expect("second bootstrap noclobber");
        let still_original: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(managed_relay.join("settings.json")).expect("re-read"),
        )
        .expect("re-parse");
        assert_eq!(still_original["env"]["ANTHROPIC_AUTH_TOKEN"], "tok-synth-1");
        assert_eq!(
            std::fs::read_to_string(managed_relay.join(".credentials.json")).expect("creds"),
            r#"{"oauth":"cred-1"}"#
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bootstrap_managed_claude_config_writes_onboarding_marker_fresh() {
        use std::os::unix::fs::PermissionsExt;

        let assert_onboarding_marker = |path: &std::path::Path| {
            let bytes = std::fs::read(path).expect(".claude.json readable");
            let text = std::str::from_utf8(&bytes).expect(".claude.json is utf-8");
            assert_eq!(
                text, "{\"hasCompletedOnboarding\":true,\"theme\":\"dark\"}\n",
                "exact onboarding bytes"
            );
            let parsed: serde_json::Value =
                serde_json::from_slice(&bytes).expect(".claude.json parses as JSON");
            assert_eq!(parsed["hasCompletedOnboarding"].as_bool(), Some(true));
            assert_eq!(parsed["theme"].as_str(), Some("dark"));
            assert_eq!(
                std::fs::metadata(path)
                    .expect(".claude.json metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        };

        let base = std::env::temp_dir().join(format!("spawn-b1-onb-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // With a host Claude dir: the marker is written alongside the auth copies.
        let host_claude = base.join("host/.claude");
        std::fs::create_dir_all(&host_claude).expect("host dir");
        std::fs::write(host_claude.join("settings.json"), r"{}").expect("host settings");
        let managed_with_host = base.join("managed-with-host");
        super::bootstrap_managed_claude_config(&managed_with_host, Some(&host_claude), false)
            .expect("bootstrap with host dir");
        assert_onboarding_marker(&managed_with_host.join(".claude.json"));

        // Without a host dir: the marker is still written before the early return.
        let managed_without_host = base.join("managed-without-host");
        super::bootstrap_managed_claude_config(&managed_without_host, None, false)
            .expect("bootstrap without host dir");
        assert_onboarding_marker(&managed_without_host.join(".claude.json"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bootstrap_managed_claude_config_preserves_existing_claude_json_bytes() {
        use std::os::unix::fs::PermissionsExt;

        let base =
            std::env::temp_dir().join(format!("spawn-b1-onb-clobber-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let host_claude = base.join("host/.claude");
        std::fs::create_dir_all(&host_claude).expect("host dir");
        let managed = base.join("managed");
        std::fs::create_dir_all(&managed).expect("managed dir");
        let claude_json = managed.join(".claude.json");
        let original = br#"{"projects":{}}"#;
        std::fs::write(&claude_json, original).expect("pre-existing .claude.json");
        std::fs::set_permissions(&claude_json, std::fs::Permissions::from_mode(0o644))
            .expect("set pre-existing mode");

        super::bootstrap_managed_claude_config(&managed, Some(&host_claude), true)
            .expect("bootstrap with existing .claude.json");

        let after = std::fs::read(&claude_json).expect("re-read .claude.json");
        assert_eq!(
            after,
            original.to_vec(),
            "existing .claude.json must stay byte-identical"
        );
        assert_eq!(
            std::fs::metadata(&claude_json)
                .expect(".claude.json metadata")
                .permissions()
                .mode()
                & 0o777,
            0o644,
            "Claude Code-owned mode must not be rewritten"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bootstrap_managed_claude_config_keeps_base_url_without_relay() {
        let base = std::env::temp_dir().join(format!("spawn-b1-direct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let host_claude = base.join("host/.claude");
        std::fs::create_dir_all(&host_claude).expect("host dir");
        let managed_direct = base.join("managed-direct");
        std::fs::write(
            host_claude.join("settings.json"),
            r#"{"model":"drift","env":{"ANTHROPIC_AUTH_TOKEN":"tok-2","ANTHROPIC_BASE_URL":"https://host.example/anthropic","ANTHROPIC_MODEL":"drift"}}"#,
        )
        .expect("write host direct");
        super::bootstrap_managed_claude_config(&managed_direct, Some(&host_claude), false)
            .expect("bootstrap direct");
        let direct_parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(managed_direct.join("settings.json")).expect("read direct"),
        )
        .expect("parse direct");
        assert!(direct_parsed.get("model").is_none(), "{direct_parsed}");
        assert_eq!(
            direct_parsed["env"]["ANTHROPIC_BASE_URL"],
            "https://host.example/anthropic"
        );
        assert_eq!(direct_parsed["env"]["ANTHROPIC_AUTH_TOKEN"], "tok-2");
        assert!(
            direct_parsed["env"].get("ANTHROPIC_MODEL").is_none(),
            "{direct_parsed}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #79's review (F4): only an absolute directory is taken; a
    /// relative one, or one under `~/` (no shell expands it here), stops the
    /// loop, and the transcripts are read as without it.
    #[test]
    fn a_claude_directory_that_is_not_absolute_is_refused() {
        for dir in ["fleet-claude", "./fleet-claude", "~/.claude-fleet", "~"] {
            let pairs = [("HOME", "/home/owner"), ("SPAWN_CLAUDE_CONFIG_DIR", dir)];
            let lookup = environment(&pairs);
            let refused = claude_config_env(&lookup).expect_err(dir);
            assert!(refused.contains("absolute"), "{refused}");
            assert_eq!(
                resolve_claude_projects(&lookup),
                "/home/owner/.claude/projects",
                "{dir}"
            );
        }
    }

    #[test]
    fn the_relay_reads_its_optional_default_profile_slots() {
        assert_eq!(resolve_model_relay(environment(&[])), None);
        assert_eq!(
            resolve_model_relay(environment(&[("SPAWN_MODEL_RELAY", "off")])),
            None
        );
        let plain = resolve_model_relay(environment(&[(
            "SPAWN_MODEL_RELAY",
            "http://127.0.0.1:8791/",
        )]))
        .expect("a relay");
        assert_eq!(plain.url, "http://127.0.0.1:8791");
        assert_eq!(plain.cheap_model, "deepseek-flash");
        assert_eq!(plain.small_model, "deepseek-flash");
        assert_eq!(plain.default_model, None);
        assert_eq!(plain.sonnet_model, None);
        assert_eq!(plain.opus_model, None);
        assert_eq!(plain.subagent_model, None);
        let slots = resolve_model_relay(environment(&[
            ("SPAWN_MODEL_RELAY", "http://127.0.0.1:8791"),
            ("SPAWN_CHEAP_MODEL", "deepseek-v4-pro"),
            ("SPAWN_SMALL_MODEL", "deepseek-flash"),
            ("SPAWN_DEFAULT_MODEL", "claude-opus-5-5"),
            ("SPAWN_SONNET_MODEL", "claude-sonnet-5-5"),
            ("SPAWN_OPUS_MODEL", ""),
            ("SPAWN_SUBAGENT_MODEL", "claude-haiku-5-5"),
        ]))
        .expect("a relay");
        assert_eq!(slots.cheap_model, "deepseek-v4-pro");
        assert_eq!(slots.default_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(slots.sonnet_model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(slots.opus_model, None, "empty reads as unset");
        assert_eq!(slots.subagent_model.as_deref(), Some("claude-haiku-5-5"));
    }

    const FLEET: &str = "postgres://fleet:pw@%2Fhome%2Fo%2Ffleet-pg%2Fsock:5442/spawn_fleet_test";
    const GATES: &str = "postgres://gate:pw@127.0.0.1:5433/spawn_test";
    const LIVE: &str = "postgres://spawn:pw@127.0.0.1:5432/spawn";
    /// The gates' server, spelt another way.
    const GATES_SOCKET: &str = "postgres://gate:pw@%2Fvar%2Frun%2Fpostgresql:5433/spawn_test";
    /// The fleet's server while it is down (see [`FLEET_UP`]).
    const FLEET_LATER: &str = "postgres://fleet:pw@%2Ftmp%2Flater:5442/spawn_fleet_test";

    static FLEET_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn identity(url: &str) -> Result<String, String> {
        match url {
            FLEET => Ok("fleet".to_string()),
            FLEET_LATER if FLEET_UP.load(std::sync::atomic::Ordering::SeqCst) => {
                Ok("later".to_string())
            }
            FLEET_LATER => Err("connection refused".to_string()),
            GATES | GATES_SOCKET => Ok("gates".to_string()),
            LIVE => Ok("live".to_string()),
            _ => Err("no such server".to_string()),
        }
    }

    fn given(fleet: &FleetTestDatabase) -> Vec<String> {
        fleet
            .environment()
            .into_iter()
            .map(|(name, value)| {
                assert_eq!(name, "SPAWN_TEST_DATABASE_URL");
                value
            })
            .collect()
    }

    fn loop_env(fleet: &str, gates: &str) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = [
            ("SPAWN_FLEET_TEST_DATABASE_URL", fleet),
            ("SPAWN_TEST_DATABASE_URL", gates),
            ("SPAWN_DATABASE_URL", LIVE),
        ]
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
        move |name| {
            pairs
                .iter()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn engines_get_the_fleet_test_server_once_it_is_known_to_be_its_own() {
        let fleet = FleetTestDatabase::from_env(loop_env(FLEET, GATES), identity).expect("set");
        assert_eq!(given(&fleet), [FLEET]);
        assert_eq!(given(&fleet), [FLEET]);
        // Unset: engines get no test database at all, not the gates'.
        let unset = environment(&[("SPAWN_TEST_DATABASE_URL", GATES)]);
        assert!(FleetTestDatabase::from_env(unset, identity).is_none());
        // Never the URLs in what the loop may print.
        assert!(!format!("{fleet:?}").contains("pw"));
    }

    #[test]
    fn a_fleet_test_server_whose_identity_cannot_be_read_is_withheld_until_it_can() {
        let fleet =
            FleetTestDatabase::from_env(loop_env(FLEET_LATER, GATES), identity).expect("set");
        assert!(given(&fleet).is_empty());
        assert!(given(&fleet).is_empty());
        let reason = fleet.withheld().expect("withheld");
        assert!(reason.contains("no readable identity"), "{reason}");
        assert!(!reason.contains("pw"), "no password in {reason}");
        // Up later: the next launch gets it.
        FLEET_UP.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(given(&fleet), [FLEET_LATER]);
        // An unreadable other server withholds it too.
        let unknown = FleetTestDatabase::from_env(
            loop_env(FLEET, "postgres://gate:pw@%2Fgone:5433/spawn_test"),
            identity,
        )
        .expect("set");
        assert!(given(&unknown).is_empty());
        let reason = unknown.withheld().expect("withheld");
        assert!(reason.contains("the gates' shared test server"), "{reason}");
        // Without the live URL it cannot be told apart: withheld.
        let alone = environment(&[("SPAWN_FLEET_TEST_DATABASE_URL", FLEET)]);
        let alone = FleetTestDatabase::from_env(alone, identity).expect("set");
        assert!(given(&alone).is_empty());
    }

    #[test]
    fn a_fleet_test_server_that_is_the_gates_or_the_live_one_is_withheld() {
        for (fleet, gates, what) in [
            (GATES, GATES, "the gates' shared test server"),
            (GATES_SOCKET, GATES, "the gates' shared test server"),
            (LIVE, GATES, "the live database"),
        ] {
            let fleet = FleetTestDatabase::from_env(loop_env(fleet, gates), identity).expect("set");
            assert!(given(&fleet).is_empty());
            let reason = fleet.withheld().expect("withheld");
            assert!(reason.contains(what), "{reason}");
            assert!(!reason.contains("pw"), "no password in {reason}");
        }
    }

    #[derive(Debug)]
    struct NoView;

    impl spawn_core::port::EngineView for NoView {
        fn name(&self) -> &'static str {
            "bwrap"
        }

        fn wrap(
            &self,
            _launch: &spawn_core::port::ViewedLaunch<'_>,
        ) -> Result<Vec<String>, String> {
            Ok(vec!["bwrap".to_string(), "--".to_string()])
        }
    }

    /// SPAWN_ENGINE_VIEW: required by default (and for an invalid value,
    /// said), off only when named; the view is made only when an enabled
    /// engine has no deny rules of its own, and a host that cannot make
    /// one refuses that engine, saying so.
    #[test]
    fn the_engine_view_is_required_by_default_and_made_only_for_sandboxed_engines() {
        use spawn_core::bridge::EngineViewPolicy;
        let claude = engines(environment(&[("HOME", "/home/a")])).expect("claude");
        let agy = engines(environment(&[
            ("HOME", "/home/a"),
            ("SPAWN_ENGINES", "claude,agy"),
        ]))
        .expect("agy");
        let made = std::cell::Cell::new(0);
        let works = |_: &dyn Fn(&str) -> Option<String>| {
            made.set(made.get() + 1);
            Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>)
        };
        let fails = |_: &dyn Fn(&str) -> Option<String>| -> Result<
            Arc<dyn spawn_core::port::EngineView>,
            String,
        > { Err("bwrap is not installed (not found on PATH)".to_string()) };

        let (policy, said) = engine_view(&environment(&[]), &claude, works);
        assert!(
            matches!(policy, EngineViewPolicy::Required(Err(_))),
            "{policy:?}"
        );
        assert_eq!(said, None);
        assert_eq!(made.get(), 0, "a Claude-only host never runs bwrap");

        let (policy, said) = engine_view(&environment(&[]), &agy, works);
        assert!(
            matches!(policy, EngineViewPolicy::Required(Ok(_))),
            "{policy:?}"
        );
        assert_eq!(said, None);
        assert_eq!(made.get(), 1);

        let (policy, said) = engine_view(
            &environment(&[("SPAWN_ENGINE_VIEW", "required")]),
            &agy,
            fails,
        );
        assert!(
            matches!(&policy, EngineViewPolicy::Required(Err(why)) if why.contains("bwrap")),
            "{policy:?}"
        );
        let said = said.expect("said");
        assert!(
            said.contains("agy will not start (engine_unavailable)"),
            "{said}"
        );

        let (policy, said) =
            engine_view(&environment(&[("SPAWN_ENGINE_VIEW", "off")]), &agy, fails);
        assert!(matches!(policy, EngineViewPolicy::Off), "{policy:?}");
        assert!(said.expect("said").contains("SPAWN_ENGINE_VIEW=off"));

        let (policy, said) =
            engine_view(&environment(&[("SPAWN_ENGINE_VIEW", "maybe")]), &agy, fails);
        assert!(
            matches!(policy, EngineViewPolicy::Required(Err(_))),
            "{policy:?}"
        );
        assert!(
            said.expect("said")
                .contains("SPAWN_ENGINE_VIEW=maybe is neither")
        );
    }

    #[test]
    fn claude_sandbox_enables_engine_view_for_claude_only_host() {
        use super::engine_view_with;
        use spawn_core::bridge::EngineViewPolicy;
        let claude_only = engines(environment(&[("HOME", "/home/a")])).expect("claude only");
        let made = std::cell::Cell::new(0);
        let works = |_: &dyn Fn(&str) -> Option<String>| {
            made.set(made.get() + 1);
            Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>)
        };
        let no_ctr = |_: &dyn Fn(&str) -> Option<String>| Err("no container".to_string());
        let (policy, said) = engine_view_with(
            &environment(&[("SPAWN_CLAUDE_SANDBOX", "1")]),
            &claude_only,
            works,
            no_ctr,
        );
        assert!(
            matches!(policy, EngineViewPolicy::Required(Ok(_))),
            "{policy:?}"
        );
        assert_eq!(said, None);
        assert_eq!(made.get(), 1);
    }

    /// `SPAWN_CLAUDE_SANDBOX=1` sandboxes an enabled `ccr` with Claude
    /// Code: the view is made for both, and when it cannot be, both are
    /// said not to start.
    #[test]
    fn claude_sandbox_covers_an_enabled_ccr() {
        use super::engine_view_with;
        use spawn_core::bridge::EngineViewPolicy;
        let with_ccr = engines(environment(&[
            ("HOME", "/home/a"),
            ("SPAWN_ENGINES", "claude,ccr"),
        ]))
        .expect("ccr");
        let sandbox = environment(&[("SPAWN_CLAUDE_SANDBOX", "1")]);
        let no_ctr = |_: &dyn Fn(&str) -> Option<String>| Err("no container".to_string());
        let works = |_: &dyn Fn(&str) -> Option<String>| {
            Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>)
        };
        let (policy, said) = engine_view_with(&sandbox, &with_ccr, works, no_ctr);
        assert!(
            matches!(policy, EngineViewPolicy::Required(Ok(_))),
            "{policy:?}"
        );
        assert_eq!(said, None);

        let fails = |_: &dyn Fn(&str) -> Option<String>| Err("bwrap is not installed".to_string());
        let (policy, said) = engine_view_with(&sandbox, &with_ccr, fails, no_ctr);
        assert!(
            matches!(policy, EngineViewPolicy::Required(Err(_))),
            "{policy:?}"
        );
        let said = said.expect("said");
        assert!(said.contains("claude, ccr will not start"), "{said}");

        // Without the sandbox, ccr keeps its deny rules and needs no view.
        let made = std::cell::Cell::new(0);
        let counted = |_: &dyn Fn(&str) -> Option<String>| {
            made.set(made.get() + 1);
            Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>)
        };
        let (policy, _) = engine_view_with(&environment(&[]), &with_ccr, counted, no_ctr);
        assert!(
            matches!(policy, EngineViewPolicy::Required(Err(_))),
            "{policy:?}"
        );
        assert_eq!(made.get(), 0);
    }

    #[test]
    fn container_engine_view_falls_back_only_on_container_namespace_block_and_fails_closed_otherwise()
     {
        use super::engine_view_with;
        use spawn_core::bridge::EngineViewPolicy;
        let agy = engines(environment(&[
            ("HOME", "/home/a"),
            ("SPAWN_ENGINES", "claude,agy"),
        ]))
        .expect("agy");
        let perm_err = "/usr/bin/bwrap does not work on this host (exit status: 1): bwrap: No permissions to create a new namespace";
        let missing_err = "bwrap is not installed (not found on PATH)";

        // Missing bwrap must NEVER fall back to ContainerView, even with SPAWN_ENGINE_VIEW=container.
        let ctr_called = std::cell::Cell::new(0);
        let (policy_missing, _) = engine_view_with(
            &environment(&[("SPAWN_ENGINE_VIEW", "container")]),
            &agy,
            |_| Err(missing_err.to_string()),
            |_| {
                ctr_called.set(ctr_called.get() + 1);
                Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>)
            },
        );
        assert!(matches!(policy_missing, EngineViewPolicy::Required(Err(_))));
        assert_eq!(ctr_called.get(), 0);

        // Bare host with EPERM: make_container fails closed.
        let (policy_bare, _) = engine_view_with(
            &environment(&[("SPAWN_ENGINE_VIEW", "container")]),
            &agy,
            |_| Err(perm_err.to_string()),
            |_| Err("refusing ContainerView on a bare host".to_string()),
        );
        assert!(
            matches!(&policy_bare, EngineViewPolicy::Required(Err(why)) if why.contains("bare host")),
            "{policy_bare:?}"
        );

        // Container namespace block inside container: falls back with clear notice.
        let (policy_ok, said_ok) = engine_view_with(
            &environment(&[("SPAWN_ENGINE_VIEW", "container")]),
            &agy,
            |_| Err(perm_err.to_string()),
            |_| Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>),
        );
        assert!(matches!(policy_ok, EngineViewPolicy::Required(Ok(_))));
        assert!(said_ok.expect("notice").contains("container view"));
    }

    /// Claude Code alone unless `SPAWN_ENGINES` names agy; agy's home,
    /// program and model from their own variables; an unknown engine is
    /// refused.
    #[test]
    fn engines_are_claude_alone_until_spawn_engines_names_agy() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(known, _)| *known == name)
                    .map(|(_, value)| (*value).to_string())
            }
        };
        assert!(
            engines(lookup(&[("HOME", "/home/a")]))
                .expect("default")
                .is_empty()
        );
        assert!(
            engines(lookup(&[("SPAWN_ENGINES", "claude")]))
                .expect("claude")
                .is_empty()
        );
        let agy = engines(lookup(&[
            ("SPAWN_ENGINES", "claude, agy,agy"),
            ("HOME", "/home/a/"),
        ]))
        .expect("agy");
        assert_eq!(agy.len(), 1);
        assert_eq!(agy[0].0, "agy");
        assert_eq!(agy[0].1.program, "agy");
        assert_eq!(agy[0].1.sessions, "/home/a/.gemini/antigravity-cli");
        assert_eq!(agy[0].1.model, None);
        let named = engines(lookup(&[
            ("SPAWN_ENGINES", "agy"),
            ("SPAWN_AGY_HOME", "/srv/agy"),
            ("SPAWN_AGY_PROGRAM", "/opt/agy/bin/agy"),
            ("SPAWN_AGY_MODEL", "gemini-3.8-flash-low"),
        ]))
        .expect("agy");
        assert_eq!(named[0].1.sessions, "/srv/agy");
        assert_eq!(named[0].1.program, "/opt/agy/bin/agy");
        assert_eq!(named[0].1.model.as_deref(), Some("gemini-3.8-flash-low"));
        assert_eq!(named[0].1.data_dir, None);
        let with_data = engines(lookup(&[
            ("SPAWN_ENGINES", "agy"),
            ("SPAWN_AGY_DATA_DIR", " /data01/agy-data/ "),
        ]))
        .expect("agy data dir");
        assert_eq!(with_data[0].1.data_dir.as_deref(), Some("/data01/agy-data"));
        assert!(!with_data[0].1.isolate_brain);
        let isolated = engines_for(
            lookup(&[
                ("SPAWN_ENGINES", "agy"),
                ("SPAWN_AGY_DATA_DIR", "/data01/agy-data"),
                ("SPAWN_AGY_ISOLATE_BRAIN", "1"),
            ]),
            true,
        )
        .expect("isolated agy");
        assert!(isolated[0].1.isolate_brain);
        assert!(
            engines(lookup(&[
                ("SPAWN_ENGINES", "agy"),
                ("SPAWN_AGY_DATA_DIR", "relative/dir"),
            ]))
            .is_err()
        );
        let codex = engines(lookup(&[
            ("SPAWN_ENGINES", "claude,codex"),
            ("SPAWN_CODEX_HOME", "/srv/codex"),
            ("SPAWN_CODEX_PROGRAM", "/opt/codex/bin/codex"),
            ("SPAWN_CODEX_MODEL", "gpt-5.4"),
        ]))
        .expect("codex");
        assert_eq!(codex.len(), 1);
        assert_eq!(codex[0].0, "codex");
        assert_eq!(codex[0].1.program, "/opt/codex/bin/codex");
        assert_eq!(codex[0].1.sessions, "/srv/codex");
        assert_eq!(codex[0].1.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(codex[0].1.data_dir, None);
        assert!(!codex[0].1.isolate_brain);
        let refused =
            engines(lookup(&[("SPAWN_ENGINES", "claude,opencode")])).expect_err("opencode");
        assert!(refused.contains("opencode"), "{refused}");
        assert!(refused.contains("ccr"), "the list names ccr: {refused}");
    }

    /// `ccr` (Claude Code on Seed Serving): Claude Code's program unless
    /// its own is named, Claude Code's transcripts (the isolated
    /// configuration directory's when set), and its model label.
    #[test]
    fn ccr_runs_claude_codes_program_and_transcripts_on_its_own_model() {
        let plain = engines_for(
            environment(&[("SPAWN_ENGINES", "claude,ccr"), ("HOME", "/home/a")]),
            true,
        )
        .expect("ccr");
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0].0, spawn_core::driver::CCR_ID);
        assert_eq!(plain[0].1.program, "claude");
        assert_eq!(
            plain[0].1.sessions,
            resolve_claude_projects(environment(&[("HOME", "/home/a")]))
        );
        assert_eq!(plain[0].1.model, None);
        assert_eq!(plain[0].1.data_dir, None);
        assert!(!plain[0].1.isolate_brain);

        let claude_program = engines_for(
            environment(&[
                ("SPAWN_ENGINES", "ccr"),
                ("SPAWN_CLAUDE_PROGRAM", "/opt/claude/bin/claude"),
                (
                    "SPAWN_CCR_MODEL",
                    " model_api/seed-serving-dev-test-20261128 ",
                ),
                ("SPAWN_CLAUDE_CONFIG_DIR", "/data/claude-fleet"),
                ("HOME", "/home/a"),
            ]),
            false,
        )
        .expect("ccr");
        assert_eq!(claude_program[0].1.program, "/opt/claude/bin/claude");
        assert_eq!(
            claude_program[0].1.model.as_deref(),
            Some("model_api/seed-serving-dev-test-20261128")
        );
        assert_eq!(claude_program[0].1.sessions, "/data/claude-fleet/projects");

        let own = engines_for(
            environment(&[
                ("SPAWN_ENGINES", "ccr,ccr,agy"),
                ("SPAWN_CLAUDE_PROGRAM", "/opt/claude/bin/claude"),
                ("SPAWN_CCR_PROGRAM", "/opt/ccr/bin/claude"),
                ("SPAWN_CCR_MODEL", "  "),
                ("SPAWN_CLAUDE_PROJECTS", "/mnt/transcripts"),
                ("HOME", "/home/a"),
            ]),
            true,
        )
        .expect("ccr and agy");
        assert_eq!(own.len(), 2);
        assert_eq!(own[0].0, "ccr");
        assert_eq!(own[0].1.program, "/opt/ccr/bin/claude");
        assert_eq!(own[0].1.model, None, "a blank label is none");
        assert_eq!(own[0].1.sessions, "/mnt/transcripts");
        assert_eq!(own[1].0, "agy");

        // A host label that is no Seed Serving label is refused at start.
        for label in ["claude-opus-5-5", "deepseek-flash", "model_api/", "ark/x y"] {
            let refused = engines_for(
                environment(&[("SPAWN_ENGINES", "ccr"), ("SPAWN_CCR_MODEL", label)]),
                true,
            )
            .expect_err(label);
            assert!(refused.contains("SPAWN_CCR_MODEL"), "{refused}");
        }
    }

    #[test]
    fn bwrap_v2_features_gate_strictly_on_herdr_backend() {
        use super::view_config_for_backend;
        let env = environment(&[
            ("HOME", "/home/u"),
            ("SPAWN_ENGINES", "agy"),
            ("SPAWN_AGY_DATA_DIR", "/data01/agy"),
            ("SPAWN_AGY_ISOLATE_BRAIN", "1"),
            ("SPAWN_SANDBOX_CANONICAL_WORKSPACE", "/workspace"),
            ("SPAWN_SANDBOX_HOME_ISOLATION", "whitelist"),
        ]);

        let herdr_view = view_config_for_backend(&env, true);
        assert_eq!(
            herdr_view.canonical_workspace,
            Some(std::path::PathBuf::from("/workspace"))
        );
        assert_eq!(
            herdr_view.home_isolation,
            spawn_host::HomeIsolation::Whitelist
        );
        assert!(herdr_view.engines.isolates_agy_brain());
        let herdr_engines = engines_for(&env, true).expect("herdr engines");
        assert!(herdr_engines[0].1.isolate_brain);

        let non_herdr_view = view_config_for_backend(&env, false);
        assert_eq!(non_herdr_view.canonical_workspace, None);
        assert_eq!(
            non_herdr_view.home_isolation,
            spawn_host::HomeIsolation::Blacklist
        );
        assert!(!non_herdr_view.engines.isolates_agy_brain());
        let non_herdr_engines = engines_for(&env, false).expect("non-herdr engines");
        assert!(!non_herdr_engines[0].1.isolate_brain);
    }

    #[test]
    fn parse_bounded_usize_handles_defaults_and_bounds() {
        use super::parse_bounded_usize;
        let none = |_: &str| None;
        assert_eq!(parse_bounded_usize(&none, "V", 8, 1, 128), Ok(8));
        let empty = |_: &str| Some("  ".to_string());
        assert_eq!(parse_bounded_usize(&empty, "V", 8, 1, 128), Ok(8));
        let valid = |_: &str| Some(" 32 ".to_string());
        assert_eq!(parse_bounded_usize(&valid, "V", 8, 1, 128), Ok(32));
        let zero = |_: &str| Some("0".to_string());
        assert!(parse_bounded_usize(&zero, "V", 8, 1, 128).is_err());
        let high = |_: &str| Some("129".to_string());
        assert!(parse_bounded_usize(&high, "V", 8, 1, 128).is_err());
    }

    #[test]
    fn bridge_scaling_and_shard_env_parsing_and_fail_closed_validation() {
        use super::{default_worker_name, parse_bridge_scaling};
        use spawn_core::bridge::{BridgeShard, ShardCoveragePolicy};

        let empty_env = environment(&[]);
        let defaults = parse_bridge_scaling(&empty_env).expect("default scaling");
        assert_eq!(defaults.max_commands_per_tick, 64);
        assert_eq!(defaults.backstops_per_pass, 8);
        assert_eq!(defaults.max_concurrent_mounts, 16);
        assert_eq!(defaults.max_concurrent_checkpoints, 16);
        assert_eq!(
            defaults.session_scan_limit,
            spawn_core::port::DEFAULT_SESSION_SCAN_LIMIT
        );
        assert_eq!(defaults.shard, BridgeShard::All);
        assert_eq!(
            defaults.shard_coverage_policy,
            ShardCoveragePolicy::RequireComplete
        );
        assert_eq!(
            default_worker_name(&empty_env, defaults.shard),
            "spawn-worker"
        );

        let custom_env = environment(&[
            ("SPAWN_MAX_COMMANDS_PER_TICK", "256"),
            ("SPAWN_BACKSTOPS_PER_PASS", "32"),
            ("SPAWN_MAX_CONCURRENT_MOUNTS", "64"),
            ("SPAWN_MAX_CONCURRENT_CHECKPOINTS", "48"),
            ("SPAWN_LIST_DIRS_LIMIT", "2048"),
            ("SPAWN_BRIDGE_SHARD", "2/8"),
        ]);
        let custom = parse_bridge_scaling(&custom_env).expect("custom scaling");
        assert_eq!(custom.max_commands_per_tick, 256);
        assert_eq!(custom.backstops_per_pass, 32);
        assert_eq!(custom.max_concurrent_mounts, 64);
        assert_eq!(custom.max_concurrent_checkpoints, 48);
        assert_eq!(custom.session_scan_limit, 2048);
        assert_eq!(custom.shard, BridgeShard::partition(2, 8).expect("shard"));
        assert_eq!(
            custom.shard_coverage_policy,
            ShardCoveragePolicy::RequireComplete
        );
        assert_eq!(
            default_worker_name(&custom_env, custom.shard),
            "spawn-worker-shard-2-of-8"
        );

        let explicit_worker = environment(&[("SPAWN_WORKER", "custom-worker")]);
        assert_eq!(
            default_worker_name(&explicit_worker, custom.shard),
            "custom-worker"
        );

        for var in [
            "SPAWN_MAX_COMMANDS_PER_TICK",
            "SPAWN_BACKSTOPS_PER_PASS",
            "SPAWN_MAX_CONCURRENT_MOUNTS",
            "SPAWN_MAX_CONCURRENT_CHECKPOINTS",
            "SPAWN_LIST_DIRS_LIMIT",
        ] {
            for bad in ["0", "-1", "+4", "abc", "1.5", "99999999999999999999999999"] {
                let bad_env = environment(&[(var, bad)]);
                assert!(
                    parse_bridge_scaling(&bad_env).is_err(),
                    "{var}={bad:?} must fail closed"
                );
            }
        }

        for bad_shard in [
            "", "   ", " 0/2 ", " 2/4 ", "0 /2", "0/2\n", "0/0", "4/4", "5/4", "-1/4", "+0/4",
            "0/", "/4", "a/b",
        ] {
            let bad_env = environment(&[("SPAWN_BRIDGE_SHARD", bad_shard)]);
            assert!(
                parse_bridge_scaling(&bad_env).is_err(),
                "SPAWN_BRIDGE_SHARD={bad_shard:?} must fail closed"
            );
        }
    }

    #[test]
    fn bridge_incomplete_shard_flag_parses_and_fails_closed() {
        use super::parse_bridge_scaling;
        use spawn_core::bridge::ShardCoveragePolicy;

        for allow_val in ["true", "1", "yes", "on", " TRUE "] {
            let allow_env = environment(&[("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS", allow_val)]);
            assert_eq!(
                parse_bridge_scaling(&allow_env)
                    .expect("valid allow override")
                    .shard_coverage_policy,
                ShardCoveragePolicy::AllowIncomplete
            );
        }
        for require_val in ["false", "0", "no", "off", " FALSE ", ""] {
            let require_env = environment(&[("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS", require_val)]);
            assert_eq!(
                parse_bridge_scaling(&require_env)
                    .expect("valid require setting")
                    .shard_coverage_policy,
                ShardCoveragePolicy::RequireComplete
            );
        }
        for bad_bool in ["maybe", "2", "enable", "true\nfalse"] {
            let bad_env = environment(&[("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS", bad_bool)]);
            assert!(
                parse_bridge_scaling(&bad_env).is_err(),
                "SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS={bad_bool:?} must fail closed"
            );
        }
    }

    #[test]
    fn model_preflight_skips_unset_off_and_stub_endpoints() {
        use super::{preflight_model_endpoints_with, resolve_judge_url, resolve_model_relay};
        use crate::Flags;
        use std::cell::Cell;

        let calls = Cell::new(0usize);
        let counting_probe = |url: &str, _timeout: std::time::Duration| {
            calls.set(calls.get() + 1);
            spawn_jev::EndpointHealth {
                status: spawn_jev::EndpointStatus::Ok,
                target: spawn_jev::sanitize_endpoint_target(url),
                http_status: Some(200),
                latency_ms: 1,
                detail: None,
            }
        };

        let empty_flags = Flags::default();
        for disabled in ["", "off", "OFF", "stub", "Stub"] {
            let pairs = [
                ("SPAWN_MODEL_RELAY", disabled),
                ("SPAWN_JUDGE_URL", disabled),
            ];
            let lookup = environment(&pairs);
            assert_eq!(resolve_model_relay(&lookup), None);
            assert_eq!(resolve_judge_url(&empty_flags, &lookup), None);
            let outcome = preflight_model_endpoints_with(
                resolve_model_relay(&lookup),
                resolve_judge_url(&empty_flags, &lookup).as_deref(),
                &lookup,
                &counting_probe,
            )
            .expect("disabled endpoints stay Ok");
            assert_eq!(outcome.model_relay, None);
            assert!(outcome.warnings.is_empty());
        }
        assert_eq!(calls.get(), 0, "disabled endpoints must never probe");

        let preflight_off = environment(&[
            ("SPAWN_MODEL_RELAY", "http://127.0.0.1:8791"),
            ("SPAWN_JUDGE_URL", "http://127.0.0.1:8790"),
            ("SPAWN_MODEL_PREFLIGHT", "off"),
        ]);
        let relay = resolve_model_relay(&preflight_off).expect("relay");
        let outcome = preflight_model_endpoints_with(
            Some(relay.clone()),
            Some("http://127.0.0.1:8790"),
            &preflight_off,
            &counting_probe,
        )
        .expect("preflight off succeeds");
        assert_eq!(outcome.model_relay, Some(relay));
        assert!(!outcome.cheap_fell_back_to_default);
        assert_eq!(calls.get(), 0, "SPAWN_MODEL_PREFLIGHT=off must skip probes");
    }

    #[test]
    fn model_preflight_healthy_endpoints_keep_relay_without_warnings() {
        use super::{preflight_model_endpoints_with, resolve_model_relay};

        let env = environment(&[
            ("SPAWN_MODEL_RELAY", "http://127.0.0.1:8791"),
            ("SPAWN_CHEAP_MODEL", "deepseek-flash"),
            ("SPAWN_DEFAULT_MODEL", "claude-opus-5-5"),
        ]);
        let relay = resolve_model_relay(&env).expect("relay");
        let ok_probe = |url: &str, _timeout: std::time::Duration| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Ok,
            target: spawn_jev::sanitize_endpoint_target(url),
            http_status: Some(200),
            latency_ms: 2,
            detail: None,
        };
        let outcome = preflight_model_endpoints_with(
            Some(relay.clone()),
            Some("http://127.0.0.1:8790"),
            &env,
            &ok_probe,
        )
        .expect("healthy endpoints succeed");
        assert_eq!(outcome.model_relay, Some(relay));
        assert!(!outcome.cheap_fell_back_to_default);
        assert_eq!(outcome.fallback_target_model, None);
        assert!(outcome.warnings.is_empty());
    }

    #[test]
    fn model_preflight_unreachable_warn_degrades_cheap_to_default_and_redacts_secrets() {
        use super::{preflight_model_endpoints_with, resolve_model_relay};

        let env_default_warn = environment(&[
            (
                "SPAWN_MODEL_RELAY",
                "http://relayuser:RelaySecretPass99@127.0.0.1:8791?api_key=RelayQueryTok88",
            ),
            ("SPAWN_CHEAP_MODEL", "deepseek-v4-pro"),
            ("SPAWN_DEFAULT_MODEL", "claude-opus-5-5"),
        ]);
        let relay = resolve_model_relay(&env_default_warn).expect("relay");
        let down_probe = |url: &str, _timeout: std::time::Duration| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Unreachable,
            target: spawn_jev::sanitize_endpoint_target(url),
            http_status: None,
            latency_ms: 4,
            detail: Some(format!(
                "connect {}: connection refused",
                spawn_jev::sanitize_endpoint_target(url)
            )),
        };

        let outcome = preflight_model_endpoints_with(
            Some(relay.clone()),
            Some("http://judgeuser:JudgeSecretPass77@127.0.0.1:8790?token=JudgeQueryTok66"),
            &env_default_warn,
            &down_probe,
        )
        .expect("default warn mode allows startup with fallback");

        assert!(
            outcome.model_relay.is_none(),
            "unreachable relay must be cleared under safe cheap fallback"
        );
        assert!(outcome.cheap_fell_back_to_default);
        assert_eq!(
            outcome.fallback_target_model.as_deref(),
            Some("claude-opus-5-5")
        );
        let joined = outcome.warnings.join("\n");
        assert!(joined.contains("slot=model_relay"), "{joined}");
        assert!(joined.contains("slot=judge"), "{joined}");
        assert!(joined.contains("127.0.0.1:8791"), "{joined}");
        assert!(joined.contains("127.0.0.1:8790"), "{joined}");
        assert!(joined.contains("cheap_fallback_to_default"), "{joined}");
        assert!(joined.contains("deepseek-v4-pro"), "{joined}");
        assert!(joined.contains("claude-opus-5-5"), "{joined}");
        for secret in [
            "RelaySecretPass99",
            "RelayQueryTok88",
            "relayuser",
            "JudgeSecretPass77",
            "JudgeQueryTok66",
            "judgeuser",
        ] {
            assert!(!joined.contains(secret), "secret {secret} leaked: {joined}");
        }

        // Opting out of cheap fallback keeps relay config attached while still warning.
        let keep_relay_env = environment(&[
            ("SPAWN_MODEL_RELAY", "http://127.0.0.1:8791"),
            ("SPAWN_CHEAP_FALLBACK", "off"),
        ]);
        let relay_keep = resolve_model_relay(&keep_relay_env).expect("relay");
        let kept = preflight_model_endpoints_with(
            Some(relay_keep.clone()),
            None,
            &keep_relay_env,
            &down_probe,
        )
        .expect("warn with keep-relay succeeds");
        assert_eq!(kept.model_relay, Some(relay_keep));
        assert!(!kept.cheap_fell_back_to_default);
    }

    /// With `ccr` enabled the preflight asks the relay's CCR health (the
    /// shared [`ModelRelay::ccr_ready`]): not ready, `strict` refuses to
    /// start and `warn` warns; without `ccr`, or `off`, nothing is asked.
    #[test]
    fn ccr_preflight_asks_the_relays_ccr_route_when_ccr_is_enabled() {
        use super::{ccr_preflight, resolve_model_relay};
        use spawn_core::bridge::ModelRelay;
        use std::cell::RefCell;
        let asked = RefCell::new(Vec::new());
        let not_ready = |relay: &ModelRelay| -> Result<(), String> {
            asked.borrow_mut().push(relay.url.clone());
            Err(spawn_core::bridge::CCR_NOT_READY.to_string())
        };
        let invalid = |_: &ModelRelay| -> Result<(), String> {
            Err("its health check answered an invalid status".to_string())
        };
        let ready = |_: &ModelRelay| -> Result<(), String> { Ok(()) };
        let env_with = |mode: &'static str, engines: &'static str| {
            environment(&[
                (
                    "SPAWN_MODEL_RELAY",
                    "http://user:Pass99@127.0.0.1:8791/v1?t=Tok77",
                ),
                ("SPAWN_ENGINES", engines),
                ("SPAWN_MODEL_PREFLIGHT", mode),
            ])
        };
        let strict = env_with("strict", "claude,ccr");
        let relay = resolve_model_relay(&strict).expect("relay");
        let err = ccr_preflight(Some(&relay), &strict, &not_ready).expect_err("strict refuses");
        assert!(err.contains("SPAWN_MODEL_PREFLIGHT=strict"), "{err}");
        assert!(err.contains("slot=ccr"), "{err}");
        assert!(err.contains("serves no CCR route"), "{err}");
        assert!(err.contains("127.0.0.1:8791"), "{err}");
        for secret in ["Pass99", "Tok77", "user"] {
            assert!(!err.contains(secret), "{secret} leaked: {err}");
        }
        let err = ccr_preflight(Some(&relay), &strict, &invalid).expect_err("strict refuses");
        assert!(err.contains("invalid status"), "{err}");
        assert_eq!(ccr_preflight(Some(&relay), &strict, &ready), Ok(None));
        let err = ccr_preflight(None, &strict, &ready).expect_err("no relay");
        assert!(err.contains("no model relay is configured"), "{err}");

        let warn = env_with("warn", "ccr");
        let warning = ccr_preflight(Some(&relay), &warn, &not_ready)
            .expect("warn starts")
            .expect("a warning");
        assert!(warning.contains("serves no CCR route"), "{warning}");
        assert!(!warning.contains("Pass99"), "{warning}");
        assert!(
            ccr_preflight(None, &warn, &ready)
                .expect("warn starts")
                .is_some_and(|w| w.contains("no model relay is configured"))
        );
        assert_eq!(ccr_preflight(Some(&relay), &warn, &ready), Ok(None));

        asked.borrow_mut().clear();
        for env in [
            env_with("off", "claude,ccr"),
            env_with("strict", "claude,agy"),
        ] {
            assert_eq!(ccr_preflight(Some(&relay), &env, &not_ready), Ok(None));
        }
        assert!(
            asked.borrow().is_empty(),
            "never asked without ccr or when off"
        );
    }

    /// With `ccr` enabled an unreachable relay is kept at startup (warned),
    /// so the Bridge and the capability probe both check it again and agree
    /// once it is back; without it, the cheap fallback clears it as before.
    #[test]
    fn model_preflight_keeps_the_relay_when_ccr_is_enabled() {
        use super::{preflight_model_endpoints_with, resolve_model_relay};
        let down_probe = |url: &str, _timeout: std::time::Duration| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Unreachable,
            target: spawn_jev::sanitize_endpoint_target(url),
            http_status: None,
            latency_ms: 4,
            detail: Some("connection refused".to_string()),
        };
        // With ccr enabled the relay is kept, so the Bridge and the
        // capability probe both check it again and agree once it is back.
        for engines in ["claude,ccr", " ccr "] {
            let ccr_env = environment(&[
                ("SPAWN_MODEL_RELAY", "http://127.0.0.1:8791"),
                ("SPAWN_ENGINES", engines),
            ]);
            let relay_ccr = resolve_model_relay(&ccr_env).expect("relay");
            let kept = preflight_model_endpoints_with(
                Some(relay_ccr.clone()),
                None,
                &ccr_env,
                &down_probe,
            )
            .expect("warn with ccr succeeds");
            assert_eq!(kept.model_relay, Some(relay_ccr), "{engines}");
            assert!(!kept.cheap_fell_back_to_default);
            let joined = kept.warnings.join("\n");
            assert!(joined.contains("keep_relay_for_ccr"), "{joined}");
            assert!(!joined.contains("cheap_fallback_to_default"), "{joined}");
        }
        // Without it, the fallback stands.
        let claude_env = environment(&[
            ("SPAWN_MODEL_RELAY", "http://127.0.0.1:8791"),
            ("SPAWN_ENGINES", "claude,agy"),
        ]);
        let relay_claude = resolve_model_relay(&claude_env).expect("relay");
        let cleared =
            preflight_model_endpoints_with(Some(relay_claude), None, &claude_env, &down_probe)
                .expect("warn succeeds");
        assert_eq!(cleared.model_relay, None);
        assert!(cleared.cheap_fell_back_to_default);
    }

    #[test]
    fn model_preflight_unreachable_strict_fails_fast_with_actionable_error() {
        use super::{preflight_model_endpoints_with, resolve_model_relay};

        let env = environment(&[
            ("SPAWN_MODEL_PREFLIGHT", "strict"),
            (
                "SPAWN_MODEL_RELAY",
                "http://strictuser:StrictSecret11@127.0.0.1:8791?api_key=StrictQuery22",
            ),
        ]);
        let relay = resolve_model_relay(&env).expect("relay");
        let down_probe = |url: &str, _timeout: std::time::Duration| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Unreachable,
            target: spawn_jev::sanitize_endpoint_target(url),
            http_status: Some(503),
            latency_ms: 9,
            detail: Some("endpoint returned HTTP 503".to_string()),
        };

        let err = preflight_model_endpoints_with(
            Some(relay),
            Some("http://j:JudgeSec33@127.0.0.1:8790?token=JTok44"),
            &env,
            &down_probe,
        )
        .expect_err("strict mode must abort startup");
        assert!(err.contains("SPAWN_MODEL_PREFLIGHT=strict"), "{err}");
        assert!(err.contains("slot=model_relay"), "{err}");
        assert!(err.contains("slot=judge"), "{err}");
        assert!(err.contains("127.0.0.1:8791"), "{err}");
        assert!(err.contains("127.0.0.1:8790"), "{err}");
        for secret in ["StrictSecret11", "StrictQuery22", "JudgeSec33", "JTok44"] {
            assert!(!err.contains(secret), "secret {secret} leaked: {err}");
        }
    }

    #[test]
    fn shared_build_caches_default_off_and_explicit_toggle_off() {
        use super::{resolve_shared_build_cache, view_config_for_backend};
        use std::path::Path;

        let ws = Path::new("/data01/spawn/workspaces");
        for off in ["0", "false", "FALSE", "no", "off", "Off"] {
            let env = environment(&[
                ("HOME", "/home/owner"),
                ("SPAWN_WORKSPACE_ROOT", "/data01/spawn/workspaces"),
                ("SPAWN_SHARED_BUILD_CACHES", off),
                ("SPAWN_SHARED_BUILD_CACHE_DIR", "/data01/custom-cache"),
            ]);
            assert_eq!(
                resolve_shared_build_cache(&env, Some(ws)),
                Ok(None),
                "{off}"
            );
            let view = view_config_for_backend(&env, true);
            assert!(view.extra_mounts.is_empty(), "{off}");
        }

        let unset = environment(&[
            ("HOME", "/home/owner"),
            ("SPAWN_WORKSPACE_ROOT", "/data01/spawn/workspaces"),
        ]);
        assert_eq!(resolve_shared_build_cache(&unset, Some(ws)), Ok(None));
        assert!(
            view_config_for_backend(&unset, true)
                .extra_mounts
                .is_empty()
        );

        let invalid_toggle = environment(&[("SPAWN_SHARED_BUILD_CACHES", "maybe")]);
        assert!(resolve_shared_build_cache(&invalid_toggle, Some(ws)).is_err());
    }

    #[test]
    fn shared_build_caches_opt_in_creates_subdirs_injects_vars_and_mounts_rw() {
        use super::{
            SHARED_BUILD_CACHE_VARS, prepare_shared_build_caches, view_config_for_backend,
            view_config_for_backend_with_cache,
        };
        use std::path::PathBuf;

        let base = std::env::temp_dir().join(format!("spawn-rt-caches-{}", std::process::id()));
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        let expected_root = ws.join(".caches");

        for val in ["1", "true", "YES", "on"] {
            let env = environment(&[("HOME", "/home/owner"), ("SPAWN_SHARED_BUILD_CACHES", val)]);
            let plan = prepare_shared_build_caches(&env, &ws).expect(val);
            assert_eq!(plan.root.as_ref(), Some(&expected_root), "{val}");
            assert_eq!(plan.env.len(), 8);
            for (var, subdir) in SHARED_BUILD_CACHE_VARS {
                let sub_path = expected_root.join(subdir);
                assert!(sub_path.is_dir(), "missing {}", sub_path.display());
                assert!(
                    plan.env
                        .contains(&((*var).to_string(), sub_path.display().to_string())),
                    "missing {var} in {:?}",
                    plan.env
                );
            }
        }

        // Sandbox ViewConfig keeps whitelist home isolation and adds a single RW ExtraMount.
        let ro_existing = expected_root.display().to_string();
        let mount_spec = format!("{ro_existing}:ro,/opt/tools:ro");
        let env_mount = environment(&[
            ("HOME", "/home/owner"),
            ("SPAWN_WORKSPACE_ROOT", ws.to_str().expect("utf8")),
            ("SPAWN_SHARED_BUILD_CACHES", "1"),
            ("SPAWN_SANDBOX_HOME_ISOLATION", "whitelist"),
            ("SPAWN_ENGINE_VIEW_WRITABLE", &mount_spec),
        ]);
        let view = view_config_for_backend(&env_mount, true);
        assert_eq!(view.home_isolation, spawn_host::HomeIsolation::Whitelist);
        let cache_mounts: Vec<&spawn_host::ExtraMount> = view
            .extra_mounts
            .iter()
            .filter(|m| m.path == expected_root)
            .collect();
        assert_eq!(cache_mounts.len(), 1, "cache mount must be deduplicated");
        assert!(cache_mounts[0].writable, "cache mount must be writable");
        assert_eq!(view.extra_mounts.len(), 2);

        let direct = view_config_for_backend_with_cache(
            &environment(&[("HOME", "/home/owner")]),
            true,
            Some(&expected_root),
        );
        assert_eq!(
            direct.extra_mounts,
            vec![spawn_host::ExtraMount {
                path: PathBuf::from(&expected_root),
                writable: true,
            }]
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shared_build_cache_dir_and_single_tool_overrides_preserve_caller_vars() {
        use super::{prepare_shared_build_caches, shared_build_cache_env};
        use std::path::PathBuf;

        let base = std::env::temp_dir().join(format!("spawn-rt-override-{}", std::process::id()));
        let ws = base.join("ws");
        let custom = base.join("shared-custom");
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        let custom_with_slash = format!("{}/", custom.display());

        // `SPAWN_SHARED_BUILD_CACHE_DIR` alone enables caching at that custom path
        // and keeps caller-set `CCACHE_DIR` and `GOCACHE` untouched.
        let env = environment(&[
            ("HOME", "/home/owner"),
            ("SPAWN_SHARED_BUILD_CACHE_DIR", &custom_with_slash),
            ("CCACHE_DIR", "/data01/caller/ccache"),
            ("GOCACHE", "/data01/caller/go-build"),
            ("PIP_CACHE_DIR", "  "),
        ]);
        let plan = prepare_shared_build_caches(&env, &ws).expect("custom cache");
        assert_eq!(plan.root, Some(custom.clone()));
        let expected: Vec<(String, String)> = vec![
            ("ZIG_GLOBAL_CACHE_DIR", custom.join("zig")),
            ("CCACHE_DIR", PathBuf::from("/data01/caller/ccache")),
            ("UV_CACHE_DIR", custom.join("uv")),
            ("SCCACHE_DIR", custom.join("sccache")),
            ("PIP_CACHE_DIR", custom.join("pip")),
            ("NPM_CONFIG_CACHE", custom.join("npm")),
            ("GOMODCACHE", custom.join("go-mod")),
            ("GOCACHE", PathBuf::from("/data01/caller/go-build")),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.display().to_string()))
        .collect();
        assert_eq!(plan.env, expected);

        let rechecked = shared_build_cache_env(&env, &custom);
        assert_eq!(rechecked, expected);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shared_build_caches_reject_relative_traversal_and_sensitive_dirs() {
        use super::resolve_shared_build_cache;
        use std::path::Path;

        let ws = Path::new("/data01/spawn/workspaces");
        for bad in [
            "caches",
            "./caches",
            "~/caches",
            "/data01/caches/../etc",
            "/data01/../caches",
            "/",
            "/tmp",
            "/etc",
            "/etc/spawn-cache",
            "/run",
            "/run/keep",
            "/run/keep/secrets",
            "/run/keep-test",
            "/run/keep-test/sub",
            "/var/run/keep",
            "/var/tmp",
            "/home",
            "/home/owner",
        ] {
            let env = environment(&[
                ("HOME", "/home/owner"),
                ("SPAWN_SHARED_BUILD_CACHE_DIR", bad),
            ]);
            assert!(
                resolve_shared_build_cache(&env, Some(ws)).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        // Symlink resolving into a sensitive directory is also rejected.
        let base = std::env::temp_dir().join(format!("spawn-rt-symlink-{}", std::process::id()));
        std::fs::create_dir_all(&base).expect("mkdir base");
        let sneak = base.join("sneaky-etc");
        std::os::unix::fs::symlink("/etc", &sneak).expect("symlink");
        let env = environment(&[
            ("HOME", "/home/owner"),
            (
                "SPAWN_SHARED_BUILD_CACHE_DIR",
                sneak.to_str().expect("utf8"),
            ),
        ]);
        assert!(resolve_shared_build_cache(&env, Some(ws)).is_err());

        // `SPAWN_SHARED_BUILD_CACHES=1` without any workspace root refuses cleanly.
        let no_ws = environment(&[("SPAWN_SHARED_BUILD_CACHES", "1")]);
        assert!(resolve_shared_build_cache(&no_ws, None).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A log that counts the records its readers are handed.
    struct Counted {
        store: Arc<spawn_postgres::PostgresStore>,
        records: std::sync::atomic::AtomicUsize,
    }

    impl Counted {
        /// Records read since the last call.
        fn take(&self) -> usize {
            self.records.swap(0, std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl spawn_core::port::EventLog for Counted {
        fn append(
            &self,
            event: spawn_core::event::NewEvent,
        ) -> Result<spawn_core::event::Appended, spawn_core::port::StoreError> {
            self.store.append(event)
        }

        fn read_global(
            &self,
            after: spawn_core::event::GlobalPosition,
            limit: usize,
        ) -> Result<Vec<spawn_core::event::EventRecord>, spawn_core::port::StoreError> {
            let batch = self.store.read_global(after, limit)?;
            self.records
                .fetch_add(batch.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(batch)
        }

        fn open_execution(
            &self,
            session: &spawn_core::id::SessionId,
        ) -> Result<Option<spawn_core::event::EventRecord>, spawn_core::port::StoreError> {
            self.store.open_execution(session)
        }
    }

    /// The backends holding `worker`'s Bridge lock in `client`'s schema.
    fn bridge_lock_holders(client: &mut postgres::Client, worker: &str) -> Vec<i32> {
        client
            .query(
                "select pid from pg_locks
                  where locktype = 'advisory' and granted and objsubid = 2
                    and classid::bigint = 1399957338
                    and objid::bigint
                        = hashtext(current_schema() || ':bridge:' || $1)::bigint & 4294967295",
                &[&worker],
            )
            .expect("the lock's holders")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }

    /// End the server session `pid`, as a lost connection does, and wait
    /// until it is gone.
    fn drop_session(client: &mut postgres::Client, pid: i32) {
        client
            .execute("select pg_terminate_backend($1)", &[&pid])
            .expect("terminate");
        for _ in 0..500 {
            let alive: bool = client
                .query_one(
                    "select exists (select 1 from pg_stat_activity where pid = $1)",
                    &[&pid],
                )
                .expect("the session")
                .get(0);
            if !alive {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("session {pid} outlived its termination");
    }

    /// After an outage the loop's runtime opens a new session in place of
    /// the one the database dropped (`Runtime::reconnect`) and keeps what
    /// the Bridge and the Observer folded: no replay, only what was appended
    /// since is read, and the Bridge's worker is owned on the new session.
    #[test]
    fn a_runtime_reconnects_without_a_replay() {
        use spawn_core::event::{EventKind, NewEvent, Source};
        use spawn_core::id::{AgentId, SessionId};
        use spawn_core::port::EventLog;

        const WORKER: &str = "spawn-loop-reconnect";
        let schema = spawn_postgres::testing::TestSchema::new("runtime_reconnect");
        let store = Arc::new(schema.store());
        let append = |count: usize| {
            for _ in 0..count {
                store
                    .append(NewEvent {
                        agent_id: AgentId::new("agent_reconnect").expect("agent"),
                        session_id: SessionId::new("session_reconnect").expect("session"),
                        execution_id: None,
                        source: Source::Observer,
                        source_event_id: None,
                        kind: EventKind::MessageReceived,
                    })
                    .expect("append");
            }
        };
        append(300);
        let log = Arc::new(Counted {
            store: store.clone(),
            records: std::sync::atomic::AtomicUsize::new(0),
        });
        let shared: Arc<dyn EventLog> = log.clone();
        let memory = Arc::new(spawn_core::memory::MemoryStore::new(
            "spawn",
            Arc::new(spawn_core::time::SystemClock),
        ));
        let mut config = spawn_core::bridge::BridgeConfig::new(WORKER);
        config.recover_worker_leases = true;
        let bridge = spawn_core::bridge::Bridge::new(
            shared.clone(),
            store.clone(),
            memory.clone(),
            memory,
            config,
        );
        let observer = spawn_core::observe::Observer::new(shared);
        let mut runtime =
            super::Runtime::recovered(bridge, observer, store.clone()).expect("the start");
        assert!(log.take() >= 300, "the start replays the log once");
        let folded = (
            runtime.bridge.session_count(),
            runtime.observer.session_count(),
        );
        assert!(folded.1 >= 1, "{folded:?}");

        // The database drops the runtime's session: the pass fails.
        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("the schema");
        let lost = bridge_lock_holders(&mut client, WORKER);
        assert_eq!(lost.len(), 1, "{lost:?}");
        drop_session(&mut client, lost[0]);
        assert!(runtime.bridge.work().is_err(), "the pass fails");

        runtime.reconnect().expect("reconnect");
        let held = bridge_lock_holders(&mut client, WORKER);
        assert_eq!(held.len(), 1, "{held:?}");
        assert_ne!(held, lost, "the new session owns the worker");
        append(2);
        runtime
            .bridge
            .work()
            .expect("the Bridge works on the new session");
        runtime.observer.tick().expect("the Observer reads on");
        let read = log.take();
        assert!(
            (2..20).contains(&read),
            "only what was appended since is read, not the log again: {read}"
        );
        assert_eq!(
            (
                runtime.bridge.session_count(),
                runtime.observer.session_count()
            ),
            folded
        );
    }

    /// PR #352's engine check across a reconnect: the reconnected session
    /// is a new backend, so the worker is registered afresh, without the
    /// check the old backend wrote, and the Bridge's next pass writes its
    /// check from the new backend (the lock holder `spawn_watched` matches
    /// by pid and start time). It does so even though the engines it sees
    /// are unchanged and the renewal interval has not run out. Both after a
    /// session still alive and after one the database ended.
    #[test]
    fn a_reconnected_runtime_writes_its_engine_check_from_the_new_backend() {
        const WORKER: &str = "spawn-loop-checked";
        let schema = spawn_postgres::testing::TestSchema::new("runtime_checked");
        let store = Arc::new(schema.store());
        let memory = Arc::new(spawn_core::memory::MemoryStore::new(
            "spawn",
            Arc::new(spawn_core::time::SystemClock),
        ));
        let mut config = spawn_core::bridge::BridgeConfig::new(WORKER);
        config.recover_worker_leases = true;
        let bridge = spawn_core::bridge::Bridge::new(
            store.clone(),
            store.clone(),
            memory.clone(),
            memory,
            config,
        );
        let observer = spawn_core::observe::Observer::new(store.clone());
        let mut runtime =
            super::Runtime::recovered(bridge, observer, store.clone()).expect("the start");
        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("the schema");
        // The worker's check: the backend that wrote it, and whether that
        // backend is the one alive with that pid (same start time).
        let checked = |client: &mut postgres::Client| -> (Option<i32>, bool) {
            let row = client
                .query_one(
                    "select b.checked_pid,
                            coalesce(b.checked_backend_start = (
                                select a.backend_start from pg_stat_activity a
                                 where a.pid = b.checked_pid), false)
                       from spawn_bridge_shards b where b.worker = $1",
                    &[&WORKER],
                )
                .expect("the registration");
            (row.get(0), row.get(1))
        };
        runtime.bridge.poll().expect("the first pass");
        let first = bridge_lock_holders(&mut client, WORKER);
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(checked(&mut client), (Some(first[0]), true));

        for cut in [false, true] {
            let before = bridge_lock_holders(&mut client, WORKER);
            if cut {
                drop_session(&mut client, before[0]);
                assert!(runtime.bridge.work().is_err(), "the pass fails");
            }
            runtime.reconnect().expect("reconnect");
            let holder = bridge_lock_holders(&mut client, WORKER);
            assert_eq!(holder.len(), 1, "{holder:?}");
            assert_ne!(holder, before, "a new backend holds the worker");
            assert_eq!(
                checked(&mut client),
                (None, false),
                "registered afresh: no check is inherited"
            );
            runtime.bridge.poll().expect("the next pass");
            assert_eq!(
                checked(&mut client),
                (Some(holder[0]), true),
                "the next pass writes its check from the new backend"
            );
        }
    }
}
