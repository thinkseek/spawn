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
    let preflight = preflight_model_endpoints_with(
        config.model_relay.take(),
        judge_url.as_deref(),
        &env_value,
        &spawn_jev::probe_http_endpoint,
    )?;
    for warning in &preflight.warnings {
        eprintln!("{warning}");
    }
    config.model_relay = preflight.model_relay;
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
    let bridge = with_fold_snapshots(
        Bridge::new(
            Arc::clone(&log),
            queue,
            workspaces,
            Arc::clone(&terminals),
            config,
        )
        .with_transcript_archive(Arc::new(transcripts))
        .with_archive_mask(Arc::new(archive_mask))
        .with_start_workspace_hook(context_start_hook(&store, root_path)?),
        &store,
    );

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

/// Goal 3 of #379: attach the PostgreSQL per-session fold snapshot store
/// to `bridge` when the cache is enabled (default). `SPAWN_FOLD_SNAPSHOTS=0`
/// leaves the Bridge folding every session from event 0 as before.
fn with_fold_snapshots(bridge: Bridge, store: &Arc<spawn_postgres::PostgresStore>) -> Bridge {
    if !fold_snapshots_enabled() {
        return bridge;
    }
    // Coerce the concrete store to the snapshot-store port at a let
    // binding; the Bridge only needs the trait.
    let fold_store: Arc<dyn spawn_core::port::SessionFoldSnapshotStore> = store.clone();
    bridge
        .with_fold_snapshot_store(fold_store)
        .with_fold_snapshot_flush_interval(fold_snapshot_flush_interval())
}

/// Goal 3 of #379: the per-session fold snapshot cache is enabled by
/// default. `SPAWN_FOLD_SNAPSHOTS=0` turns both hydration and persistence
/// off, so a cold start folds every session from event 0 as before.
fn fold_snapshots_enabled() -> bool {
    env_value("SPAWN_FOLD_SNAPSHOTS").as_deref() != Some("0")
}

/// The resident loop's periodic fold-snapshot flush interval
/// (`SPAWN_FOLD_SNAPSHOT_FLUSH_MS`, default 10 000 ms, clamped to 1 s..1 h).
/// Recovery and one-shot `tick` flush dirty sessions immediately regardless.
fn fold_snapshot_flush_interval() -> std::time::Duration {
    let ms = env_value("SPAWN_FOLD_SNAPSHOT_FLUSH_MS")
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(10_000)
        .clamp(1_000, 3_600_000);
    std::time::Duration::from_millis(ms)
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
    // engine does from its files and screen. The supervisor's pane (plus any
    // valid `session_*` IDs listed in `SPAWN_GATEWAY_SESSIONS`) gets its own
    // restricted login: it reads the fleet and commands workers through the
    // gateway, nothing more.
    // Without an owner password there is no supervisor login to hand out:
    // fatal on a supervised host, irrelevant elsewhere.
    let passfile = crate::config::pg_passfile();
    match spawn_postgres::role_url_with_passfile(
        &required_env("SPAWN_DATABASE_URL")?,
        crate::supervise::SUPERVISOR_PRINCIPAL,
        passfile.as_deref(),
    ) {
        Ok(url) => {
            for session in gateway_sessions(&env_value) {
                config.session_environment.push((
                    session,
                    vec![
                        ("SPAWN_DATABASE_URL".to_string(), url.clone()),
                        ("SPAWN_GATEWAY".to_string(), "1".to_string()),
                    ],
                ));
            }
        }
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

/// Session IDs receiving the restricted supervisor login + gateway flag:
/// always [`supervise::SUPERVISOR_SESSION`], plus any valid `session_*` IDs
/// named in comma-separated `SPAWN_GATEWAY_SESSIONS`.
fn gateway_sessions(env_value: &impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = vec![supervise::SUPERVISOR_SESSION.to_string()];
    if let Some(raw) = env_value("SPAWN_GATEWAY_SESSIONS") {
        for token in raw.split(',').map(str::trim) {
            if token
                .strip_prefix("session_")
                .is_some_and(|rest| !rest.is_empty())
                && !token.chars().any(char::is_whitespace)
                && !out.iter().any(|existing| existing == token)
            {
                out.push(token.to_string());
            }
        }
    }
    out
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
fn resolve_model_relay(lookup: impl Fn(&str) -> Option<String>) -> Option<ModelRelay> {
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
/// (`claude`, `agy`, `codex`, `gemini`), `claude` alone when unset, so that
/// landing an engine enables nothing until the owner names it. agy's home is
/// `SPAWN_AGY_HOME` (else `$HOME/.gemini/antigravity-cli`), its program
/// `SPAWN_AGY_PROGRAM` (else `agy`) and its model `SPAWN_AGY_MODEL` (unset, a
/// start of agy is refused: agy left to pick falls back to its costliest
/// model). Codex's home is `SPAWN_CODEX_HOME` (else `$HOME/.codex`), program
/// `SPAWN_CODEX_PROGRAM` and model `SPAWN_CODEX_MODEL`. Gemini's home is
/// `SPAWN_GEMINI_HOME` (else `$HOME/.gemini`), program `SPAWN_GEMINI_PROGRAM`
/// (else `gemini`) and model `SPAWN_GEMINI_MODEL`. An unknown name stops
/// `spawn loop`, said.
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
        let engine_home = if name == spawn_core::driver::GEMINI_ID {
            // Gemini CLI resolves its state as `$HOME/.gemini` (no
            // `GEMINI_HOME` override upstream); `SPAWN_GEMINI_HOME` names the
            // same global directory for an isolated host layout.
            let gemini_home = lookup("SPAWN_GEMINI_HOME").unwrap_or_else(|| {
                let user = lookup("HOME").unwrap_or_else(|| "/root".to_string());
                format!(
                    "{}/{}",
                    user.trim_end_matches('/'),
                    spawn_core::driver::GEMINI_HOME
                )
            });
            spawn_core::driver::EngineHome {
                program: lookup("SPAWN_GEMINI_PROGRAM").unwrap_or_else(|| "gemini".to_string()),
                sessions: gemini_home,
                model: lookup("SPAWN_GEMINI_MODEL"),
                data_dir: None,
                isolate_brain: false,
            }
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
                    if cheap_fallback_enabled(lookup) {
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
        FleetTestDatabase, auto_trust, claude_config_env, engine_view, engine_view_with, engines,
        engines_for, gateway_sessions, path_env, resolve_claude_projects, resolve_model_relay,
        supply_pa_env,
    };
    use spawn_core::bridge::LaunchEnvironment;
    use std::sync::Arc;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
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
            Ok(vec!["bwrap".into(), "--".into()])
        }
    }

    #[test]
    fn env_isolation_and_managed_claude_bootstrap_matrix() {
        use std::os::unix::fs::PermissionsExt;

        assert!(
            auto_trust(crate::resolve::Mode::parse(None).unwrap())
                && !auto_trust(crate::resolve::Mode::parse(Some("off")).unwrap())
        );
        assert_eq!(
            gateway_sessions(&env(&[(
                "SPAWN_GATEWAY_SESSIONS",
                " session_r1, session_supervisor, bad, session_r1, session_r2 "
            )])),
            vec![
                crate::supervise::SUPERVISOR_SESSION,
                "session_r1",
                "session_r2"
            ]
        );
        assert_eq!(
            supply_pa_env(env(&[("SUPPLY_PA_DEPS", "/d")])),
            [("SUPPLY_PA_DEPS".into(), "/d".into())]
        );
        assert_eq!(
            path_env(env(&[("PATH", "/bin")])),
            [("PATH".into(), "/bin".into())]
        );
        assert_eq!(
            resolve_claude_projects(env(&[("HOME", "/h")])),
            "/h/.local/state/spawn/claude-config/projects"
        );
        assert_eq!(
            resolve_claude_projects(env(&[
                ("HOME", "/h"),
                ("SPAWN_CLAUDE_CONFIG_DIR", "inherit")
            ])),
            "/h/.claude/projects"
        );
        assert_eq!(
            resolve_claude_projects(env(&[("SPAWN_CLAUDE_PROJECTS", "/mnt/t")])),
            "/mnt/t"
        );
        assert_eq!(
            claude_config_env(env(&[("HOME", "/h"), ("SPAWN_CLAUDE_DATA_DIR", "/srv/d/")])),
            Ok(vec![("CLAUDE_CONFIG_DIR".into(), "/srv/d/config".into())])
        );
        assert_eq!(
            claude_config_env(env(&[("HOME", "/h"), ("SPAWN_CLAUDE_CONFIG_DIR", "host")])),
            Ok(Vec::new())
        );
        assert!(
            claude_config_env(env(&[
                ("HOME", "/h"),
                ("SPAWN_CLAUDE_CONFIG_DIR", "~/.claude")
            ]))
            .is_err()
        );

        let base = std::env::temp_dir().join(format!("spawn-rt-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let host = base.join("host/.claude");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(
            host.join("settings.json"),
            r#"{"model":"drift","env":{"ANTHROPIC_AUTH_TOKEN":"tok1","ANTHROPIC_BASE_URL":"https://h/api","ANTHROPIC_MODEL":"drift","UNRELATED":"x"}}"#,
        )
        .unwrap();
        std::fs::write(host.join(".credentials.json"), r#"{"oauth":"c1"}"#).unwrap();
        let m_relay = base.join("m-relay");
        super::bootstrap_managed_claude_config(&m_relay, Some(&host), true).unwrap();
        assert_eq!(
            std::fs::metadata(&m_relay).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let p: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(m_relay.join("settings.json")).unwrap())
                .unwrap();
        assert!(
            p["env"]["ANTHROPIC_AUTH_TOKEN"] == "tok1"
                && p["env"].get("ANTHROPIC_BASE_URL").is_none()
                && p.get("model").is_none()
                && std::fs::read_to_string(m_relay.join(".claude.json"))
                    .unwrap()
                    .contains("hasCompletedOnboarding")
        );
        std::fs::write(host.join(".credentials.json"), r#"{"oauth":"CHANGED"}"#).unwrap();
        super::bootstrap_managed_claude_config(&m_relay, Some(&host), true).unwrap();
        assert_eq!(
            std::fs::read_to_string(m_relay.join(".credentials.json")).unwrap(),
            r#"{"oauth":"c1"}"#
        );
        let m_direct = base.join("m-direct");
        super::bootstrap_managed_claude_config(&m_direct, Some(&host), false).unwrap();
        let pd: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(m_direct.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(pd["env"]["ANTHROPIC_BASE_URL"], "https://h/api");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn engines_view_policy_and_bridge_scaling_matrix() {
        use spawn_core::bridge::{BridgeShard, EngineViewPolicy, ShardCoveragePolicy};

        let all = engines(env(&[
            ("HOME", "/h"),
            ("SPAWN_ENGINES", "agy,codex,gemini"),
            ("SPAWN_CODEX_HOME", "/srv/c"),
        ]))
        .unwrap();
        assert_eq!(
            all.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["agy", "codex", "gemini"]
        );
        assert!(engines(env(&[("SPAWN_ENGINES", "opencode")])).is_err());
        let hv = super::view_config_for_backend(
            &env(&[
                ("HOME", "/h"),
                ("SPAWN_ENGINES", "agy"),
                ("SPAWN_AGY_DATA_DIR", "/d"),
                ("SPAWN_AGY_ISOLATE_BRAIN", "1"),
                ("SPAWN_SANDBOX_CANONICAL_WORKSPACE", "/w"),
                ("SPAWN_SANDBOX_HOME_ISOLATION", "whitelist"),
            ]),
            true,
        );
        assert!(hv.canonical_workspace.is_some() && hv.engines.isolates_agy_brain());
        assert!(
            !super::view_config_for_backend(
                &env(&[
                    ("HOME", "/h"),
                    ("SPAWN_ENGINES", "agy"),
                    ("SPAWN_AGY_ISOLATE_BRAIN", "1")
                ]),
                false
            )
            .engines
            .isolates_agy_brain()
        );

        let works = |_: &dyn Fn(&str) -> Option<String>| {
            Ok(Arc::new(NoView) as Arc<dyn spawn_core::port::EngineView>)
        };
        let (pol, _) = engine_view(&env(&[]), &all, works);
        assert!(matches!(pol, EngineViewPolicy::Required(Ok(_))));
        let (pol_ctr, notice) = engine_view_with(
            &env(&[("SPAWN_ENGINE_VIEW", "container")]),
            &all,
            |_| Err("bwrap: No permissions to create a new namespace".into()),
            works,
        );
        assert!(
            matches!(pol_ctr, EngineViewPolicy::Required(Ok(_)))
                && notice.unwrap().contains("container view")
        );
        let (pol_miss, _) = engine_view_with(
            &env(&[("SPAWN_ENGINE_VIEW", "container")]),
            &all,
            |_| Err("bwrap is not installed".into()),
            works,
        );
        assert!(matches!(pol_miss, EngineViewPolicy::Required(Err(_))));

        let sc = super::parse_bridge_scaling(&env(&[
            ("SPAWN_MAX_COMMANDS_PER_TICK", "256"),
            ("SPAWN_BRIDGE_SHARD", "2/8"),
            ("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS", "true"),
        ]))
        .unwrap();
        assert_eq!(
            (sc.max_commands_per_tick, sc.shard, sc.shard_coverage_policy),
            (
                256,
                BridgeShard::partition(2, 8).unwrap(),
                ShardCoveragePolicy::AllowIncomplete
            )
        );
        assert_eq!(
            super::default_worker_name(&env(&[]), sc.shard),
            "spawn-worker-shard-2-of-8"
        );
        assert!(super::parse_bridge_scaling(&env(&[("SPAWN_BRIDGE_SHARD", "4/4")])).is_err());
        assert!(
            super::parse_bridge_scaling(&env(&[("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS", "maybe")]))
                .is_err()
        );
        assert_eq!(
            super::parse_bounded_usize(&|_| Some("32".into()), "V", 8, 1, 128),
            Ok(32)
        );
        assert!(super::parse_bounded_usize(&|_| Some("0".into()), "V", 8, 1, 128).is_err());
        let _ = engines_for(
            env(&[("SPAWN_ENGINES", "agy"), ("SPAWN_AGY_ISOLATE_BRAIN", "1")]),
            true,
        )
        .unwrap();
    }

    #[test]
    fn relay_preflight_and_fleet_test_db_matrix() {
        use super::preflight_model_endpoints_with;
        const FLEET: &str = "postgres://f:pw@%2Ftmp%2Ff:5442/f";
        const GATES: &str = "postgres://g:pw@127.0.0.1:5433/g";
        const LIVE: &str = "postgres://s:pw@127.0.0.1:5432/s";

        assert_eq!(
            resolve_model_relay(env(&[("SPAWN_MODEL_RELAY", "off")])),
            None
        );
        let warn_env = env(&[
            (
                "SPAWN_MODEL_RELAY",
                "http://u:RelaySecretPass99@127.0.0.1:8791?api_key=RelayQueryTok88",
            ),
            ("SPAWN_CHEAP_MODEL", "deepseek-v4-pro"),
            ("SPAWN_DEFAULT_MODEL", "claude-opus-5-5"),
        ]);
        let relay = resolve_model_relay(&warn_env).unwrap();
        let down = |url: &str, _| spawn_jev::EndpointHealth {
            status: spawn_jev::EndpointStatus::Unreachable,
            target: spawn_jev::sanitize_endpoint_target(url),
            http_status: Some(503),
            latency_ms: 4,
            detail: Some("down".into()),
        };
        let out = preflight_model_endpoints_with(
            Some(relay),
            Some("http://j:JudgeSec77@127.0.0.1:8790"),
            &warn_env,
            &down,
        )
        .unwrap();
        assert!(out.model_relay.is_none() && out.cheap_fell_back_to_default);
        let w = out.warnings.join("\n");
        assert!(
            !w.contains("RelaySecretPass99")
                && !w.contains("RelayQueryTok88")
                && !w.contains("JudgeSec77")
        );
        let strict_env = env(&[
            ("SPAWN_MODEL_PREFLIGHT", "strict"),
            ("SPAWN_MODEL_RELAY", "http://u:Sec11@127.0.0.1:8791"),
        ]);
        let err = preflight_model_endpoints_with(
            resolve_model_relay(&strict_env),
            None,
            &strict_env,
            &down,
        )
        .unwrap_err();
        assert!(err.contains("SPAWN_MODEL_PREFLIGHT=strict") && !err.contains("Sec11"));

        let id_fn = |u: &str| match u {
            FLEET => Ok("fleet".into()),
            GATES => Ok("gates".into()),
            LIVE => Ok("live".into()),
            _ => Err("down".into()),
        };
        let ok_db = FleetTestDatabase::from_env(
            env(&[
                ("SPAWN_FLEET_TEST_DATABASE_URL", FLEET),
                ("SPAWN_TEST_DATABASE_URL", GATES),
                ("SPAWN_DATABASE_URL", LIVE),
            ]),
            id_fn,
        )
        .unwrap();
        assert_eq!(
            ok_db.environment(),
            vec![("SPAWN_TEST_DATABASE_URL".into(), FLEET.into())]
        );
        let bad_db = FleetTestDatabase::from_env(
            env(&[
                ("SPAWN_FLEET_TEST_DATABASE_URL", GATES),
                ("SPAWN_TEST_DATABASE_URL", GATES),
                ("SPAWN_DATABASE_URL", LIVE),
            ]),
            id_fn,
        )
        .unwrap();
        assert!(bad_db.environment().is_empty() && !bad_db.withheld().unwrap().contains("pw"));
    }

    #[test]
    fn shared_build_caches_opt_in_and_security_refusals_matrix() {
        use super::{
            prepare_shared_build_caches, resolve_shared_build_cache, view_config_for_backend,
        };

        let base = std::env::temp_dir().join(format!("spawn-rt-cache-{}", std::process::id()));
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        assert_eq!(
            resolve_shared_build_cache(&env(&[("SPAWN_SHARED_BUILD_CACHES", "off")]), Some(&ws)),
            Ok(None)
        );
        let plan = prepare_shared_build_caches(
            &env(&[
                ("SPAWN_SHARED_BUILD_CACHES", "1"),
                ("CCACHE_DIR", "/caller/cc"),
            ]),
            &ws,
        )
        .unwrap();
        assert!(
            plan.root == Some(ws.join(".caches"))
                && plan
                    .env
                    .contains(&("CCACHE_DIR".into(), "/caller/cc".into()))
        );
        let view = view_config_for_backend(
            &env(&[
                ("HOME", "/h"),
                ("SPAWN_WORKSPACE_ROOT", ws.to_str().unwrap()),
                ("SPAWN_SHARED_BUILD_CACHES", "1"),
            ]),
            true,
        );
        assert!(
            view.extra_mounts
                .iter()
                .any(|m| m.path == ws.join(".caches") && m.writable)
        );
        for bad in ["./rel", "/etc", "/run/keep/secrets", "/home/owner"] {
            assert!(
                resolve_shared_build_cache(
                    &env(&[
                        ("HOME", "/home/owner"),
                        ("SPAWN_SHARED_BUILD_CACHE_DIR", bad)
                    ]),
                    Some(&ws)
                )
                .is_err()
            );
        }
        let sneak = base.join("sneak");
        std::os::unix::fs::symlink("/etc", &sneak).unwrap();
        assert!(
            resolve_shared_build_cache(
                &env(&[("SPAWN_SHARED_BUILD_CACHE_DIR", sneak.to_str().unwrap())]),
                Some(&ws)
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    struct Counted {
        store: Arc<spawn_postgres::PostgresStore>,
        records: std::sync::atomic::AtomicUsize,
    }

    impl spawn_core::port::EventLog for Counted {
        fn append(
            &self,
            e: spawn_core::event::NewEvent,
        ) -> Result<spawn_core::event::Appended, spawn_core::port::StoreError> {
            self.store.append(e)
        }
        fn read_global(
            &self,
            after: spawn_core::event::GlobalPosition,
            limit: usize,
        ) -> Result<Vec<spawn_core::event::EventRecord>, spawn_core::port::StoreError> {
            let b = self.store.read_global(after, limit)?;
            self.records
                .fetch_add(b.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(b)
        }
        fn open_execution(
            &self,
            s: &spawn_core::id::SessionId,
        ) -> Result<Option<spawn_core::event::EventRecord>, spawn_core::port::StoreError> {
            self.store.open_execution(s)
        }
    }

    #[test]
    fn runtime_reconnects_without_replay_and_rewrites_engine_check_from_new_backend() {
        use spawn_core::event::{EventKind, NewEvent, Source};
        use spawn_core::id::{AgentId, SessionId};
        use spawn_core::port::EventLog;

        const WORKER: &str = "spawn-loop-reconnect";
        let schema = spawn_postgres::testing::TestSchema::new("runtime_reconnect");
        let store = Arc::new(schema.store());
        let append = |n: usize| {
            for _ in 0..n {
                store
                    .append(NewEvent {
                        agent_id: AgentId::new("agent_reconnect").unwrap(),
                        session_id: SessionId::new("session_reconnect").unwrap(),
                        execution_id: None,
                        source: Source::Observer,
                        source_event_id: None,
                        kind: EventKind::MessageReceived {},
                    })
                    .unwrap();
            }
        };
        append(300);
        let log = Arc::new(Counted {
            store: store.clone(),
            records: std::sync::atomic::AtomicUsize::new(0),
        });
        let shared: Arc<dyn EventLog> = log.clone();
        let mem = Arc::new(spawn_core::memory::MemoryStore::new(
            "spawn",
            Arc::new(spawn_core::time::SystemClock),
        ));
        let mut cfg = spawn_core::bridge::BridgeConfig::new(WORKER);
        cfg.recover_worker_leases = true;
        let mut rt = super::Runtime::recovered(
            spawn_core::bridge::Bridge::new(shared.clone(), store.clone(), mem.clone(), mem, cfg),
            spawn_core::observe::Observer::new(shared),
            store.clone(),
        )
        .unwrap();
        assert!(log.records.swap(0, std::sync::atomic::Ordering::SeqCst) >= 300);
        rt.bridge.poll().unwrap();

        let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
        client
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .unwrap();
        let holders = |c: &mut postgres::Client| -> Vec<i32> {
            c.query(
                "select pid from pg_locks where locktype = 'advisory' and granted and objsubid = 2 \
                 and classid::bigint = 1399957338 and objid::bigint = hashtext(current_schema() || ':bridge:' || $1)::bigint & 4294967295",
                &[&WORKER],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
        };
        let checked = |c: &mut postgres::Client| -> (Option<i32>, bool) {
            let r = c
                .query_one(
                    "select b.checked_pid, coalesce(b.checked_backend_start = (select a.backend_start from pg_stat_activity a where a.pid = b.checked_pid), false) \
                     from spawn_bridge_shards b where b.worker = $1",
                    &[&WORKER],
                )
                .unwrap();
            (r.get(0), r.get(1))
        };
        let lost = holders(&mut client);
        assert_eq!(checked(&mut client), (Some(lost[0]), true));
        client
            .execute("select pg_terminate_backend($1)", &[&lost[0]])
            .unwrap();
        for _ in 0..500 {
            let alive: bool = client
                .query_one(
                    "select exists (select 1 from pg_stat_activity where pid = $1)",
                    &[&lost[0]],
                )
                .unwrap()
                .get(0);
            if !alive {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(rt.bridge.work().is_err());
        rt.reconnect().unwrap();
        let held = holders(&mut client);
        assert!(held.len() == 1 && held != lost && checked(&mut client) == (None, false));
        append(2);
        rt.bridge.poll().unwrap();
        rt.observer.tick().unwrap();
        assert!((2..20).contains(&log.records.swap(0, std::sync::atomic::Ordering::SeqCst)));
        assert_eq!(checked(&mut client), (Some(held[0]), true));
    }
}
