//! Bridge and Observer runtime assembly over PostgreSQL and host adapters.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_core::bridge::{
    Bridge, BridgeConfig, BridgeShard, LaunchEnvironment, LeaseRecovery, ModelRelay, TrustDialog,
};
use spawn_core::observe::{Observer, StateJudge};
use spawn_core::port::{CommandQueue, EventLog, StartWorkspaceHook, TerminalHost, WorkspaceStore};
use spawn_jev::{JevConfig, JevJudge};

use crate::Flags;
use crate::config::{
    WorkspaceSettings, env_or, env_value, open_store, required_env, spawn_program, workspace_root,
};
use crate::{context, sources, supervise};

pub(crate) struct Runtime {
    pub(crate) bridge: Bridge,
    pub(crate) observer: Observer,
    pub(crate) judge: Option<Arc<dyn StateJudge>>,
    pub(crate) guardian_judge: crate::guardian_judge::GuardianJudge,
    store: Arc<spawn_postgres::PostgresStore>,
}

impl Runtime {
    pub(crate) fn recovered(
        mut bridge: Bridge,
        mut observer: Observer,
        store: Arc<spawn_postgres::PostgresStore>,
    ) -> Result<Self, String> {
        observer
            .recover_from(|fold| bridge.recover_beside(fold))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            bridge,
            observer,
            judge: None,
            guardian_judge: crate::guardian_judge::GuardianJudge::default(),
            store,
        })
    }

    pub(crate) fn with_judge(mut self, judge: Arc<dyn StateJudge>) -> Self {
        self.judge = Some(judge);
        self
    }

    pub(crate) fn reconnect(&mut self) -> Result<(), String> {
        self.store.reconnect().map_err(|e| e.to_string())?;
        self.bridge.name_retaken();
        Ok(())
    }
}

pub(crate) fn runtime(flags: &Flags) -> Result<Runtime, String> {
    runtime_with(flags, LeaseRecovery::TakeOver)
}

pub(crate) fn tick_runtime(flags: &Flags) -> Result<Runtime, String> {
    runtime_with(flags, LeaseRecovery::Skip)
}

fn init_archive_mask(
    root: &str,
    config: &BridgeConfig,
) -> Result<
    (
        spawn_host::archive_mask::CollectorMask,
        spawn_host::archive_mask::LoopRoots,
    ),
    String,
> {
    let mut roots = vec![PathBuf::from(root), PathBuf::from(&config.claude_projects)];
    for (_, home) in &config.engines {
        for p in home.transcript_roots(None) {
            if !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    let (archive_mask, stand_in) = spawn_host::archive_mask::CollectorMask::from_config(
        &roots,
        &crate::config::collector_mask_config(),
    );
    if let Some(s) = &stand_in {
        eprintln!("{}", s.said());
    }
    if let Err(why) = archive_mask.preflight() {
        if env_value("SPAWN_ARCHIVE_MASK_STRICT").as_deref() == Some("1") {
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
    Ok((archive_mask, pinned))
}

fn runtime_with(flags: &Flags, lease_recovery: LeaseRecovery) -> Result<Runtime, String> {
    crate::config::require_git()?;
    let store = Arc::new(open_store()?);
    let repo = flags
        .get("repo")
        .or_else(|| env_value("SPAWN_GIT_REPO"))
        .ok_or_else(|| "--repo or SPAWN_GIT_REPO is required".to_string())?;
    let root = workspace_root(flags)
        .ok_or_else(|| "--root or SPAWN_WORKSPACE_ROOT is required".to_string())?;
    let root_path = Path::new(&root);
    let settings = WorkspaceSettings::from_env(root_path)?;
    let default_store = settings.store_with_pg(Path::new(&repo), root_path, store.clone())?;
    let missions = Arc::new(sources::MissionWorkspaces::new(
        &default_store,
        root_path,
        store.clone(),
        settings.factory(root_path),
    ));
    let workspaces: Arc<dyn WorkspaceStore> = missions.clone();
    let mut host = crate::config::terminal_host()?;
    let mut config = bridge_config_for(true, root_path)?;
    let envelope_settings = crate::envelope::EnvelopeSettings::from_lookup(&env_value)?;
    let active_envelope = crate::envelope::ActiveEnvelope::activate(envelope_settings);
    if let crate::envelope::ActiveEnvelope::Unavailable { ref error } = active_envelope {
        eprintln!("spawn loop: resource envelopes unavailable ({error}); running without scopes");
    }
    if let Err(e) = active_envelope.record_if_changed(&store) {
        eprintln!("spawn: host.envelope: {e}");
    }
    for (k, v) in active_envelope.launch_env(&env_value) {
        config.environment.retain(|(known, _)| *known != k);
        config.environment.push((k, v));
    }
    let judge_url = resolve_judge_url(flags, env_value);
    let preflight = preflight_model_endpoints_with(
        config.model_relay.take(),
        judge_url.as_deref(),
        &env_value,
        &spawn_jev::probe_http_endpoint,
    )?;
    for w in &preflight.warnings {
        eprintln!("{w}");
    }
    config.model_relay = preflight.model_relay;
    config.lease_recovery = lease_recovery;
    let (archive_mask, pinned) = init_archive_mask(&root, &config)?;
    if let Some(projects) = pinned.projects {
        host = host.with_files_beneath(projects);
    }
    let terminals: Arc<dyn TerminalHost> = Arc::new(host);
    let log: Arc<dyn EventLog> = store.clone();
    let queue: Arc<dyn CommandQueue> = store.clone();
    let transcripts = spawn_host::LocalTranscriptArchive::for_loop(pinned.workspace);
    let marked = serde_json::json!({ "type": "host.messages_marked", "started_at_ms": store.now_ms().unwrap_or_default() });
    if let Err(e) = store.host_record(&marked) {
        eprintln!("spawn: host.messages_marked: {e}");
    }
    let mut bridge = Bridge::new(
        Arc::clone(&log),
        queue,
        workspaces,
        Arc::clone(&terminals),
        config,
    )
    .with_transcript_archive(Arc::new(transcripts))
    .with_archive_mask(Arc::new(archive_mask))
    .with_start_workspace_hook(context_start_hook(&store, root_path)?);
    if let Some(admission) =
        crate::envelope::HostExecutionAdmission::from_active(Arc::clone(&store), &active_envelope)
    {
        bridge = bridge.with_execution_admission(admission);
    }
    if env_value("SPAWN_FOLD_SNAPSHOTS").as_deref() != Some("0") {
        let fold_store: Arc<dyn spawn_core::port::SessionFoldSnapshotStore> = store.clone();
        let ms = env_value("SPAWN_FOLD_SNAPSHOT_FLUSH_MS")
            .and_then(|r| r.parse::<u64>().ok())
            .unwrap_or(10_000)
            .clamp(1_000, 3_600_000);
        bridge = bridge
            .with_fold_snapshot_store(fold_store)
            .with_fold_snapshot_flush_interval(std::time::Duration::from_millis(ms));
    }
    let context = context::HostContext::new(Arc::clone(&store), terminals);
    let mut observer = Observer::new(log).with_context(Arc::new(context));
    let mut attached_judge: Option<Arc<dyn StateJudge>> = None;
    if let Some(j) = judge(flags) {
        let watched: Arc<dyn StateJudge> =
            Arc::new(crate::judge_watch::WatchedJudge::new(j, store.clone()));
        observer = observer.with_judge(Arc::clone(&watched));
        attached_judge = Some(watched);
    }
    let mut recovered = Runtime::recovered(bridge, observer, store)?;
    if let Some(j) = attached_judge {
        recovered = recovered.with_judge(j);
    }
    if let Err(e) = missions.republish() {
        eprintln!("sources: {e}; a push lost with the last process waits for its next");
    }
    Ok(recovered)
}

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

fn trust_dialog(mode: crate::resolve::Mode) -> TrustDialog {
    if mode == crate::resolve::Mode::Off {
        TrustDialog::Owner
    } else {
        TrustDialog::Bridge
    }
}

fn parse_bool_opt(raw: Option<&str>) -> Option<Result<bool, &str>> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    Some(match trimmed.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(trimmed),
    })
}

fn env_is_truthy(lookup: &dyn Fn(&str) -> Option<String>, var: &str) -> bool {
    matches!(parse_bool_opt(lookup(var).as_deref()), Some(Ok(true)))
}

fn parse_bounded_usize(
    lookup: &dyn Fn(&str) -> Option<String>,
    var: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    let Some(raw) = lookup(var).filter(|t| !t.trim().is_empty()) else {
        return Ok(default);
    };
    let trimmed = raw.trim();
    if trimmed.bytes().all(|b| b.is_ascii_digit())
        && let Ok(v) = trimmed.parse::<usize>()
        && (min..=max).contains(&v)
    {
        return Ok(v);
    }
    Err(format!(
        "{var}={trimmed:?} must be a whole number from {min} to {max}"
    ))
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

fn parse_bridge_scaling(lookup: &dyn Fn(&str) -> Option<String>) -> Result<BridgeScaling, String> {
    use spawn_core::bridge::ShardCoveragePolicy;
    let shard = match lookup("SPAWN_BRIDGE_SHARD") {
        None => BridgeShard::All,
        Some(raw) => BridgeShard::parse(&raw)
            .map_err(|r| format!("SPAWN_BRIDGE_SHARD={raw:?} is invalid: {r}"))?,
    };
    let shard_coverage_policy = match parse_bool_opt(
        lookup("SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS").as_deref(),
    ) {
        None | Some(Ok(false)) => ShardCoveragePolicy::RequireComplete,
        Some(Ok(true)) => ShardCoveragePolicy::AllowIncomplete,
        Some(Err(bad)) => {
            return Err(format!(
                "SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS={bad:?} must be a boolean (true/false/1/0/yes/no/on/off)"
            ));
        }
    };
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
        shard,
        shard_coverage_policy,
    })
}

fn default_worker_name(lookup: &dyn Fn(&str) -> Option<String>, shard: BridgeShard) -> String {
    if let Some(w) = lookup("SPAWN_WORKER").filter(|t| !t.trim().is_empty()) {
        return w;
    }
    match shard {
        BridgeShard::All => "spawn-worker".to_string(),
        BridgeShard::Partition(p) => format!("spawn-worker-shard-{}-of-{}", p.index(), p.total()),
    }
}

pub(crate) fn view_config_for_backend(
    lookup: &dyn Fn(&str) -> Option<String>,
    herdr_backend: bool,
) -> spawn_host::ViewConfig {
    let ws_root = lookup("SPAWN_WORKSPACE_ROOT")
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .map(PathBuf::from);
    let shared_cache = resolve_shared_build_cache(lookup, ws_root.as_deref())
        .ok()
        .flatten();
    view_config_for_backend_with_cache(lookup, herdr_backend, shared_cache.as_deref())
}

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
    if claude_sandbox_enabled(&env_value) {
        config.claude_view = spawn_core::bridge::ClaudeView::Sandboxed;
    }
    let (policy, said) = bridge_engine_view(
        &env_value,
        &config.engines,
        herdr_backend,
        shared_cache.root.as_deref(),
    );
    if let Some(s) = said {
        eprintln!("{s}");
    }
    config.engine_view = policy;
    config.model_relay = resolve_model_relay(env_value);
    config.trust_dialog = trust_dialog(crate::resolve::Mode::from_env().0);
    config.screen_quiet = std::time::Duration::from_millis(
        env_value("SPAWN_SCREEN_QUIET_MS")
            .and_then(|t| t.parse().ok())
            .unwrap_or(500),
    );
    match spawn_host::InotifyWatch::new() {
        Ok(watch) => config.watch = Some(Arc::new(watch)),
        Err(e) => eprintln!(
            "spawn: {e}; every live execution's transcript and exit status are read on every pass"
        ),
    }
    config.environment.extend(path_env(env_value));
    config.environment.extend(supply_pa_env(env_value));
    config.environment.extend(shared_cache.env);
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
    let passfile = crate::config::pg_passfile();
    match spawn_postgres::role_url_with_passfile(
        &required_env("SPAWN_DATABASE_URL")?,
        crate::supervise::SUPERVISOR_PRINCIPAL,
        passfile.as_deref(),
    ) {
        Ok(url) => {
            let routing_env = gateway_routing_env(&env_value);
            for session in gateway_sessions(&env_value) {
                let mut vars = vec![
                    ("SPAWN_DATABASE_URL".to_string(), url.clone()),
                    ("SPAWN_GATEWAY".to_string(), "1".to_string()),
                ];
                vars.extend(routing_env.iter().cloned());
                config.session_environment.push((session, vars));
            }
        }
        Err(e) if crate::config::supervised() => return Err(e),
        Err(_) => {}
    }
    if let Some(fleet) = FleetTestDatabase::from_env(env_value, fleet_cluster_identity) {
        config.launch_environment = Some(Arc::new(fleet));
    }
    Ok(config)
}

fn fleet_cluster_identity(url: &str) -> Result<String, String> {
    spawn_postgres::cluster_identity_with_passfile(url, crate::config::pg_passfile().as_deref())
        .map_err(|e| e.to_string())
}

fn gateway_routing_env(env_value: &impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    const STATIC_KEYS: &[&str] = &[
        "SPAWN_GRADING_REPROBE_SECS",
        "SPAWN_AXIS_CLASSIFIER_MODE",
        "SPAWN_AXIS_CLASSIFIER_BASE_URL",
        "SPAWN_AXIS_CLASSIFIER_MODEL",
        "SPAWN_AXIS_CLASSIFIER_TOKEN_FILE",
        "SPAWN_AXIS_CLASSIFIER_SETTINGS",
        "SPAWN_AXIS_CLASSIFIER_STATE_FILE",
        "SPAWN_AXIS_CLASSIFIER_COOLDOWN_SECS",
    ];
    let mut out = Vec::new();
    for &key in STATIC_KEYS {
        if let Some(val) = env_value(key).filter(|v| !v.is_empty()) {
            out.push((key.to_string(), val));
        }
    }
    for idx in 1..=8 {
        for suffix in ["BASE_URL", "MODEL", "TOKEN_FILE"] {
            let key = format!("SPAWN_AXIS_CLASSIFIER_FALLBACK_{idx}_{suffix}");
            if let Some(val) = env_value(&key).filter(|v| !v.is_empty()) {
                out.push((key, val));
            }
        }
    }
    out
}

fn gateway_sessions(env_value: &impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut out = vec![supervise::SUPERVISOR_SESSION.to_string()];
    if let Some(raw) = env_value("SPAWN_GATEWAY_SESSIONS") {
        for tok in raw.split(',').map(str::trim) {
            if tok.strip_prefix("session_").is_some_and(|r| !r.is_empty())
                && !tok.chars().any(char::is_whitespace)
                && !out.iter().any(|e| e == tok)
            {
                out.push(tok.to_string());
            }
        }
    }
    out
}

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

const BARE_SYSTEM_DIRS: &str = "/ /bin /boot /dev /etc /home /lib /lib64 /media /mnt /opt /proc \
    /root /run /sbin /srv /sys /tmp /usr /usr/local /var /var/cache /var/lib /var/run /var/tmp";
const SENSITIVE_SUBTREES: &str = "/etc /proc /sys /dev /boot /bin /sbin /lib /lib64 /usr \
    /run/keep /run/keep-test /var/run/keep /var/run/keep-test";

fn normalize_cache_path(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for c in path.components() {
        if !matches!(c, Component::CurDir) {
            normal.push(c.as_os_str());
        }
    }
    if normal.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normal
    }
}

fn reject_forbidden_cache_path(path: &Path, var: &str, home: Option<&str>) -> Result<(), String> {
    let text = path.to_string_lossy();
    if BARE_SYSTEM_DIRS
        .split_whitespace()
        .any(|d| d == text.as_ref())
    {
        return Err(format!(
            "{var} cannot target bare system directory {text:?}"
        ));
    }
    if SENSITIVE_SUBTREES
        .split_whitespace()
        .any(|p| path.starts_with(Path::new(p)))
    {
        return Err(format!(
            "{var} cannot target sensitive system directory {text:?}"
        ));
    }
    if let Some(hp) = home
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(Path::new)
        .filter(|p| p.is_absolute())
    {
        let norm = normalize_cache_path(hp);
        if path == norm || std::fs::canonicalize(&norm).ok().is_some_and(|c| path == c) {
            return Err(format!(
                "{var} cannot target $HOME directly ({text:?}); use a subdirectory"
            ));
        }
    }
    Ok(())
}

fn validate_shared_build_cache_dir(
    raw: &str,
    var: &str,
    home: Option<&str>,
) -> Result<PathBuf, String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return Err(format!("{var} must be a non-empty clean path, not {raw:?}"));
    }
    let path = Path::new(t);
    if !path.is_absolute() {
        return Err(format!("{var} must be an absolute path, not {t:?}"));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("{var} must not contain '..' segments, got {t:?}"));
    }
    let norm = normalize_cache_path(path);
    reject_forbidden_cache_path(&norm, var, home)?;
    if let Ok(canon) = std::fs::canonicalize(&norm) {
        reject_forbidden_cache_path(&canon, var, home)?;
    }
    Ok(norm)
}

pub(crate) fn resolve_shared_build_cache(
    lookup: &dyn Fn(&str) -> Option<String>,
    workspace_root: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let toggle = match parse_bool_opt(lookup("SPAWN_SHARED_BUILD_CACHES").as_deref()) {
        None => None,
        Some(Ok(b)) => Some(b),
        Some(Err(bad)) => {
            return Err(format!(
                "SPAWN_SHARED_BUILD_CACHES={bad:?} must be 1|true|yes|on or 0|false|no|off"
            ));
        }
    };
    if toggle == Some(false) {
        return Ok(None);
    }
    let home = lookup("HOME");
    if let Some(dir) = lookup("SPAWN_SHARED_BUILD_CACHE_DIR")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return validate_shared_build_cache_dir(
            &dir,
            "SPAWN_SHARED_BUILD_CACHE_DIR",
            home.as_deref(),
        )
        .map(Some);
    }
    if toggle == Some(true) {
        let ws = workspace_root.ok_or_else(|| "SPAWN_SHARED_BUILD_CACHES=1 requires a workspace root (set --root / SPAWN_WORKSPACE_ROOT or SPAWN_SHARED_BUILD_CACHE_DIR)".to_string())?;
        if !ws.is_absolute()
            || ws.components().any(|c| matches!(c, Component::ParentDir))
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
            .map(|v| Arc::new(v) as Arc<dyn spawn_core::port::EngineView>)
        },
        |l| {
            spawn_host::ContainerView::new(view_config_for_backend_with_cache(
                l,
                herdr_backend,
                shared_cache_mount,
            ))
            .map(|v| Arc::new(v) as Arc<dyn spawn_core::port::EngineView>)
        },
    )
}

pub(crate) fn shared_build_cache_env(
    lookup: &dyn Fn(&str) -> Option<String>,
    cache_root: &Path,
) -> Vec<(String, String)> {
    SHARED_BUILD_CACHE_VARS
        .iter()
        .map(|(var, sub)| {
            let val = lookup(var)
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| cache_root.join(sub).display().to_string());
            ((*var).to_string(), val)
        })
        .collect()
}

fn ensure_shared_build_cache_dirs(cache_root: &Path) -> Result<(), String> {
    std::fs::create_dir_all(cache_root).map_err(|e| {
        format!(
            "create shared build cache directory {}: {e}",
            cache_root.display()
        )
    })?;
    for (_, sub) in SHARED_BUILD_CACHE_VARS {
        let dir = cache_root.join(sub);
        std::fs::create_dir_all(&dir).map_err(|e| {
            format!(
                "create shared build cache subdirectory {}: {e}",
                dir.display()
            )
        })?;
    }
    Ok(())
}

fn apply_shared_build_cache_mount(cfg: &mut spawn_host::ViewConfig, cache_root: &Path) {
    let target_norm = normalize_cache_path(cache_root);
    let target_canon = std::fs::canonicalize(&target_norm).ok();
    if let Some(existing) = cfg.extra_mounts.iter_mut().find(|m| {
        let mn = normalize_cache_path(&m.path);
        mn == target_norm
            || target_canon
                .as_ref()
                .is_some_and(|c| std::fs::canonicalize(&mn).ok().as_ref() == Some(c))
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
    let Some(root) = resolve_shared_build_cache(lookup, Some(workspace_root))? else {
        return Ok(SharedBuildCachePlan {
            root: None,
            env: Vec::new(),
        });
    };
    ensure_shared_build_cache_dirs(&root)?;
    let env = shared_build_cache_env(lookup, &root);
    Ok(SharedBuildCachePlan {
        root: Some(root),
        env,
    })
}

fn passthrough_env(lookup: impl Fn(&str) -> Option<String>, name: &str) -> Vec<(String, String)> {
    lookup(name)
        .filter(|v| !v.is_empty())
        .map(|v| vec![(name.to_string(), v)])
        .unwrap_or_default()
}
fn path_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    passthrough_env(lookup, "PATH")
}
fn supply_pa_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    passthrough_env(lookup, "SUPPLY_PA_DEPS")
}

const TEST_DATABASE: &str = "SPAWN_TEST_DATABASE_URL";
type Identity = fn(&str) -> Result<String, String>;

struct FleetTestDatabase {
    fleet: String,
    others: Vec<(&'static str, &'static str, String)>,
    identity: Identity,
    state: std::sync::Mutex<FleetCheck>,
}

#[derive(Default)]
struct FleetCheck {
    given: bool,
    told: Option<String>,
}

impl std::fmt::Debug for FleetTestDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self.others.iter().map(|(n, ..)| *n).collect();
        f.debug_struct("FleetTestDatabase")
            .field("others", &names)
            .finish_non_exhaustive()
    }
}

impl FleetTestDatabase {
    fn from_env(lookup: impl Fn(&str) -> Option<String>, identity: Identity) -> Option<Self> {
        let fleet = lookup("SPAWN_FLEET_TEST_DATABASE_URL")?;
        let others = [
            (TEST_DATABASE, "the gates' shared test server"),
            ("SPAWN_DATABASE_URL", "the live database"),
        ]
        .into_iter()
        .filter_map(|(n, w)| lookup(n).map(|u| (n, w, u)))
        .collect();
        Some(Self {
            fleet,
            others,
            identity,
            state: std::sync::Mutex::new(FleetCheck::default()),
        })
    }

    fn withheld(&self) -> Option<String> {
        if self.others.is_empty() {
            return Some(
                "SPAWN_DATABASE_URL is unset, so the fleet's test server cannot be told apart from the live one".to_string(),
            );
        }
        let fleet = match (self.identity)(&self.fleet) {
            Ok(id) => id,
            Err(e) => {
                return Some(format!(
                    "the fleet's test server has no readable identity: {e}"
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
                Err(e) => return Some(format!("{what} ({name}) has no readable identity: {e}")),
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
                            "bridge: the fleet's test server checks out; engines started from now on get SPAWN_TEST_DATABASE_URL"
                        );
                    }
                }
                Some(reason) => {
                    if state.told.as_ref() != Some(&reason) {
                        eprintln!(
                            "bridge: engines get no SPAWN_TEST_DATABASE_URL: {reason} (checked again at each launch)"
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

fn is_disabled_endpoint(raw: &str) -> bool {
    let t = raw.trim();
    t.is_empty() || t.eq_ignore_ascii_case("off") || t.eq_ignore_ascii_case("stub")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelPreflightMode {
    Warn,
    Strict,
    Off,
}

impl ModelPreflightMode {
    fn parse(raw: Option<&str>) -> (Self, Option<String>) {
        let t = raw.map(str::trim).filter(|v| !v.is_empty());
        match t.map(str::to_ascii_lowercase).as_deref() {
            None | Some("warn") => (Self::Warn, None),
            Some("strict") => (Self::Strict, None),
            Some("off") => (Self::Off, None),
            Some(_) => (
                Self::Warn,
                Some(format!(
                    "spawn: SPAWN_MODEL_PREFLIGHT={} is neither warn, strict, nor off: read as warn",
                    t.unwrap_or_default()
                )),
            ),
        }
    }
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

fn resolve_model_relay(lookup: impl Fn(&str) -> Option<String>) -> Option<ModelRelay> {
    let val = |n: &str| {
        lookup(n)
            .map(|r| r.trim().to_string())
            .filter(|t| !t.is_empty())
    };
    let url = val("SPAWN_MODEL_RELAY").filter(|u| !is_disabled_endpoint(u))?;
    let or = |n: &str, fb: &str| val(n).unwrap_or_else(|| fb.to_string());
    Some(ModelRelay {
        url: url.trim_end_matches('/').to_string(),
        cheap_model: or("SPAWN_CHEAP_MODEL", "deepseek-flash"),
        small_model: or("SPAWN_SMALL_MODEL", "deepseek-flash"),
        default_model: val("SPAWN_DEFAULT_MODEL"),
        sonnet_model: val("SPAWN_SONNET_MODEL"),
        opus_model: val("SPAWN_OPUS_MODEL"),
        subagent_model: val("SPAWN_SUBAGENT_MODEL"),
    })
}

static CLAUDE_BOOTSTRAP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeConfigResolution {
    Explicit(String),
    DefaultManaged(String),
    InheritedEnv(String),
    InheritHost,
}

fn clean_abs_dir(raw: &str) -> Option<String> {
    let t = raw.trim();
    t.starts_with('/').then(|| {
        let c = t.trim_end_matches('/');
        if c.is_empty() {
            "/".to_string()
        } else {
            c.to_string()
        }
    })
}

pub(crate) fn resolve_claude_config(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<ClaudeConfigResolution, String> {
    if let Some(raw) = lookup("SPAWN_CLAUDE_CONFIG_DIR")
        && !raw.trim().is_empty()
    {
        let t = raw.trim();
        if t.eq_ignore_ascii_case("inherit") || t.eq_ignore_ascii_case("host") {
            return Ok(ClaudeConfigResolution::InheritHost);
        }
        return clean_abs_dir(t).map(ClaudeConfigResolution::Explicit).ok_or_else(|| {
            format!("SPAWN_CLAUDE_CONFIG_DIR must be an absolute path (or inherit/host), not {raw:?}")
        });
    }
    let clean_home = lookup("HOME").as_deref().and_then(clean_abs_dir);
    if let Some(ambient) = lookup("CLAUDE_CONFIG_DIR")
        .as_deref()
        .and_then(clean_abs_dir)
    {
        let host_dot = clean_home
            .as_deref()
            .is_some_and(|h| ambient == format!("{}/.claude", h.trim_end_matches('/')));
        if !host_dot && ambient != "/" {
            return Ok(ClaudeConfigResolution::InheritedEnv(ambient));
        }
    }
    for (var, suffix) in [
        ("SPAWN_CLAUDE_DATA_DIR", "config"),
        ("XDG_STATE_HOME", "spawn/claude-config"),
    ] {
        if let Some(base) = lookup(var)
            .as_deref()
            .and_then(clean_abs_dir)
            .filter(|d| d != "/")
        {
            return Ok(ClaudeConfigResolution::DefaultManaged(format!(
                "{base}/{suffix}"
            )));
        }
    }
    if let Some(home) = clean_home {
        return Ok(ClaudeConfigResolution::DefaultManaged(format!(
            "{}/.local/state/spawn/claude-config",
            home.trim_end_matches('/')
        )));
    }
    Ok(ClaudeConfigResolution::InheritHost)
}

pub(crate) fn claude_config_dir(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, String> {
    Ok(match resolve_claude_config(lookup)? {
        ClaudeConfigResolution::Explicit(d)
        | ClaudeConfigResolution::DefaultManaged(d)
        | ClaudeConfigResolution::InheritedEnv(d) => Some(d),
        ClaudeConfigResolution::InheritHost => None,
    })
}

#[cfg(test)]
fn claude_config_env(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(String, String)>, String> {
    Ok(match resolve_claude_config(lookup)? {
        ClaudeConfigResolution::Explicit(d) | ClaudeConfigResolution::DefaultManaged(d) => {
            vec![("CLAUDE_CONFIG_DIR".to_string(), d)]
        }
        ClaudeConfigResolution::InheritedEnv(_) | ClaudeConfigResolution::InheritHost => Vec::new(),
    })
}

fn sanitize_claude_settings_json(
    src: &serde_json::Value,
    relay_configured: bool,
) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(h) = src.get("apiKeyHelper") {
        out.insert("apiKeyHelper".to_string(), h.clone());
    }
    if let Some(src_env) = src.get("env").and_then(serde_json::Value::as_object) {
        let mut env = serde_json::Map::new();
        for key in ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"] {
            if let Some(v) = src_env.get(key) {
                env.insert(key.to_string(), v.clone());
            }
        }
        if !relay_configured && let Some(v) = src_env.get("ANTHROPIC_BASE_URL") {
            env.insert("ANTHROPIC_BASE_URL".to_string(), v.clone());
        }
        if !env.is_empty() {
            out.insert("env".to_string(), serde_json::Value::Object(env));
        }
    }
    serde_json::Value::Object(out)
}

fn ensure_dir_0700(dir: &Path, label: &str) -> Result<(), String> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if !m.file_type().is_symlink() && m.is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "{label} {} exists and is not a real directory",
            dir.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("create {label} {}: {e}", dir.display()))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("chmod {label} {}: {e}", dir.display()))
        }
        Err(e) => Err(format!("inspect {label} {}: {e}", dir.display())),
    }
}

fn write_file_atomic_noclobber_0600(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    match std::fs::symlink_metadata(dst) {
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("inspect {}: {e}", dst.display())),
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", dst.display()))?;
    let (tmp, mut file) = loop {
        let seq = CLAUDE_BOOTSTRAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = parent.join(format!(".bootstrap-{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&p)
        {
            Ok(f) => break (p, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(format!(
                    "create temporary bootstrap file {}: {e}",
                    p.display()
                ));
            }
        }
    };
    let res = file.write_all(bytes);
    drop(file);
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write {}: {e}", dst.display()));
    }
    if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("chmod {}: {e}", dst.display()));
    }
    let link = std::fs::hard_link(&tmp, dst);
    let _ = std::fs::remove_file(&tmp);
    match link {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("publish {}: {e}", dst.display())),
    }
}

fn bootstrap_managed_claude_config(
    managed_dir: &Path,
    host_claude_dir: Option<&Path>,
    relay_configured: bool,
) -> Result<(), String> {
    ensure_dir_0700(managed_dir, "managed Claude config directory")?;
    write_file_atomic_noclobber_0600(
        &managed_dir.join(".claude.json"),
        b"{\"hasCompletedOnboarding\":true,\"theme\":\"dark\"}\n",
    )?;
    let Some(host_dir) = host_claude_dir else {
        return Ok(());
    };
    let missing = |p: &Path| {
        std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    let dst_settings = managed_dir.join("settings.json");
    let src_settings = host_dir.join("settings.json");
    if missing(&dst_settings) && std::fs::metadata(&src_settings).is_ok_and(|m| m.is_file()) {
        let raw = std::fs::read_to_string(&src_settings)
            .map_err(|e| format!("read {}: {e}", src_settings.display()))?;
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|_| format!("parse {} as JSON failed", src_settings.display()))?;
        let mut bytes =
            serde_json::to_vec_pretty(&sanitize_claude_settings_json(&parsed, relay_configured))
                .map_err(|e| format!("encode {}: {e}", dst_settings.display()))?;
        bytes.push(b'\n');
        write_file_atomic_noclobber_0600(&dst_settings, &bytes)?;
    }
    let dst_creds = managed_dir.join(".credentials.json");
    let src_creds = host_dir.join(".credentials.json");
    if missing(&dst_creds) && std::fs::metadata(&src_creds).is_ok_and(|m| m.is_file()) {
        let bytes =
            std::fs::read(&src_creds).map_err(|e| format!("read {}: {e}", src_creds.display()))?;
        write_file_atomic_noclobber_0600(&dst_creds, &bytes)?;
    }
    Ok(())
}

pub(crate) fn engines(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Vec<(String, spawn_core::driver::EngineHome)>, String> {
    engines_for(lookup, true)
}

fn engines_for(
    lookup: impl Fn(&str) -> Option<String>,
    herdr_backend: bool,
) -> Result<Vec<(String, spawn_core::driver::EngineHome)>, String> {
    use spawn_core::driver::{
        AGY_HOME, CODEX_HOME, CODEX_ID, DEFAULT, EngineHome, GEMINI_HOME, GEMINI_ID,
    };
    let named = lookup("SPAWN_ENGINES").unwrap_or_else(|| DEFAULT.to_string());
    let mut engines = Vec::new();
    let default_home = |sub: &str| {
        let user = lookup("HOME").unwrap_or_else(|| "/root".to_string());
        format!("{}/{sub}", user.trim_end_matches('/'))
    };
    for name in named.split(',').map(str::trim).filter(|n| !n.is_empty()) {
        if spawn_core::driver::driver(name).is_none() {
            let known: Vec<_> = spawn_core::driver::drivers()
                .iter()
                .map(|d| d.id())
                .collect();
            return Err(format!(
                "SPAWN_ENGINES names {name}, which is no engine: the engines are {}",
                known.join(", ")
            ));
        }
        if name == DEFAULT || engines.iter().any(|(k, _)| k == name) {
            continue;
        }
        let (home_var, sub, prog_var, prog_def, model_var) = if name == GEMINI_ID {
            (
                "SPAWN_GEMINI_HOME",
                GEMINI_HOME,
                "SPAWN_GEMINI_PROGRAM",
                "gemini",
                "SPAWN_GEMINI_MODEL",
            )
        } else if name == CODEX_ID {
            (
                "SPAWN_CODEX_HOME",
                CODEX_HOME,
                "SPAWN_CODEX_PROGRAM",
                "codex",
                "SPAWN_CODEX_MODEL",
            )
        } else {
            (
                "SPAWN_AGY_HOME",
                AGY_HOME,
                "SPAWN_AGY_PROGRAM",
                "agy",
                "SPAWN_AGY_MODEL",
            )
        };
        let (data_dir, isolate_brain) = if name != GEMINI_ID && name != CODEX_ID {
            let data_dir = match lookup("SPAWN_AGY_DATA_DIR") {
                Some(dir) if !dir.trim().is_empty() => {
                    Some(clean_abs_dir(&dir).ok_or_else(|| {
                        format!("SPAWN_AGY_DATA_DIR must be an absolute path, not {dir:?}")
                    })?)
                }
                _ => None,
            };
            let iso = herdr_backend
                && data_dir.is_some()
                && env_is_truthy(&lookup, "SPAWN_AGY_ISOLATE_BRAIN");
            (data_dir, iso)
        } else {
            (None, false)
        };
        engines.push((
            name.to_string(),
            EngineHome {
                program: lookup(prog_var).unwrap_or_else(|| prog_def.to_string()),
                sessions: lookup(home_var).unwrap_or_else(|| default_home(sub)),
                model: lookup(model_var),
                data_dir,
                isolate_brain,
            },
        ));
    }
    Ok(engines)
}

pub(crate) fn engine_view(
    lookup: &dyn Fn(&str) -> Option<String>,
    enabled: &[(String, spawn_core::driver::EngineHome)],
    make: impl FnOnce(
        &dyn Fn(&str) -> Option<String>,
    ) -> Result<Arc<dyn spawn_core::port::EngineView>, String>,
) -> (spawn_core::bridge::EngineViewPolicy, Option<String>) {
    engine_view_with(lookup, enabled, make, |l| {
        spawn_host::ContainerView::new(spawn_host::ViewConfig::from_env(l))
            .map(|v| Arc::new(v) as Arc<dyn spawn_core::port::EngineView>)
    })
}

pub(crate) fn claude_sandbox_enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    env_is_truthy(lookup, "SPAWN_CLAUDE_SANDBOX")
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
                .is_some_and(|d| d.traits().guard == spawn_core::driver::Guard::Sandbox)
        })
        .map(|(id, _)| id.as_str())
        .collect();
    if claude_sandbox_enabled(lookup) && !sandboxed.contains(&spawn_core::driver::DEFAULT) {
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
    let append_note = |said: &mut Option<String>, note: String| {
        *said = Some(said.take().map_or(note.clone(), |b| format!("{b}\n{note}")));
    };
    let view = match make(lookup) {
        Ok(v) => Ok(v),
        Err(why) if container_mode && spawn_host::container::is_container_namespace_block(&why) => {
            match make_container(lookup) {
                Ok(cv) => {
                    append_note(
                        &mut said,
                        format!(
                            "spawn: bwrap blocked by outer container ({why}); falling back to \
                             container view (no inner mount isolation) for {}",
                            sandboxed.join(", ")
                        ),
                    );
                    Ok(cv)
                }
                Err(ce) => Err(format!("{why}; {ce}")),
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
        append_note(
            &mut said,
            format!(
                "spawn: no filesystem view on this host ({why}): {} will not start (engine_unavailable){suffix}",
                sandboxed.join(", ")
            ),
        );
    }
    (EngineViewPolicy::Required(view), said)
}

pub(crate) fn claude_projects() -> String {
    resolve_claude_projects(env_value)
}

fn resolve_claude_projects(lookup: impl Fn(&str) -> Option<String>) -> String {
    if let Some(p) = lookup("SPAWN_CLAUDE_PROJECTS") {
        return p;
    }
    if let Ok(Some(dir)) = claude_config_dir(&lookup) {
        return format!("{}/projects", dir.trim_end_matches('/'));
    }
    let home = lookup("HOME").unwrap_or_else(|| "/root".to_string());
    format!("{}/.claude/projects", home.trim_end_matches('/'))
}

fn resolve_judge_url(flags: &Flags, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    flags
        .get("judge-url")
        .or_else(|| lookup("SPAWN_JUDGE_URL"))
        .map(|r| r.trim().to_string())
        .filter(|u| !is_disabled_endpoint(u))
}

fn preflight_msg(slot: &str, h: &spawn_jev::EndpointHealth, hint: &str) -> String {
    let detail = h.detail.as_deref().unwrap_or("endpoint unreachable");
    format!(
        "spawn preflight: slot={slot} target={} status={} latency_ms={} detail=\"{detail}\" hint=\"{hint}\"",
        h.target,
        h.status.as_str(),
        h.latency_ms,
    )
}

fn preflight_model_endpoints_with(
    relay: Option<ModelRelay>,
    judge_url: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
    probe: &dyn Fn(&str, std::time::Duration) -> spawn_jev::EndpointHealth,
) -> Result<ModelPreflightOutcome, String> {
    let (mode, notice) = ModelPreflightMode::parse(lookup("SPAWN_MODEL_PREFLIGHT").as_deref());
    let mut warnings: Vec<String> = notice.into_iter().collect();
    if mode == ModelPreflightMode::Off {
        return Ok(ModelPreflightOutcome {
            model_relay: relay,
            cheap_fell_back_to_default: false,
            fallback_target_model: None,
            warnings,
        });
    }
    let (mut effective_relay, mut cheap_fell_back_to_default, mut fallback_target_model) =
        (relay, false, None);
    let mut strict_errors = Vec::new();
    if let Some(relay_cfg) = effective_relay.clone() {
        let h = probe(&relay_cfg.url, spawn_jev::DEFAULT_PROBE_TIMEOUT);
        if !h.status.is_ok() {
            let msg = preflight_msg(
                "model_relay",
                &h,
                "verify spawn-model-relay is running (or set SPAWN_MODEL_RELAY=off / SPAWN_MODEL_PREFLIGHT=off)",
            );
            if mode == ModelPreflightMode::Strict {
                strict_errors.push(msg);
            } else {
                warnings.push(msg);
                if cheap_fallback_enabled(lookup) {
                    let fb = relay_cfg
                        .default_model
                        .clone()
                        .unwrap_or_else(|| "claude-default".to_string());
                    fallback_target_model.clone_from(&relay_cfg.default_model);
                    cheap_fell_back_to_default = true;
                    effective_relay = None;
                    warnings.push(format!(
                        "spawn preflight warning: slot=model_relay action=cheap_fallback_to_default \
                         cheap_model={} fallback_model={fb} target={} \
                         hint=\"unreachable model relay cleared at startup so sessions fall back to the direct/default path (set SPAWN_CHEAP_FALLBACK=off to keep relay or SPAWN_MODEL_PREFLIGHT=strict to abort)\"",
                        relay_cfg.cheap_model, h.target,
                    ));
                }
            }
        }
    }
    if let Some(url) = judge_url
        .map(str::trim)
        .filter(|u| !is_disabled_endpoint(u))
    {
        let h = probe(url, spawn_jev::DEFAULT_PROBE_TIMEOUT);
        if !h.status.is_ok() {
            let msg = preflight_msg(
                "judge",
                &h,
                "verify spawn-jev-relay is running (or set SPAWN_JUDGE_URL=off to rely on deterministic Observer rules)",
            );
            if mode == ModelPreflightMode::Strict {
                strict_errors.push(msg);
            } else {
                warnings.push(msg);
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

fn judge(flags: &Flags) -> Option<Arc<dyn StateJudge>> {
    let mut cfg = JevConfig::new(&resolve_judge_url(flags, env_value)?);
    if let Some(m) = env_value("SPAWN_JUDGE_MODEL").filter(|m| !m.trim().is_empty()) {
        cfg.model = m;
    }
    Some(Arc::new(JevJudge::new(cfg)))
}

#[cfg(test)]
mod tests {
    use super::{
        FleetTestDatabase, TrustDialog, claude_config_env, engine_view, engine_view_with, engines,
        engines_for, gateway_routing_env, gateway_sessions, path_env, resolve_claude_projects,
        resolve_model_relay, supply_pa_env, trust_dialog,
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

        assert_eq!(
            [None, Some("off")].map(|m| trust_dialog(crate::resolve::Mode::parse(m).unwrap())),
            [TrustDialog::Bridge, TrustDialog::Owner]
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

    // `read_global` exposes only events below the commit watermark's safe xid.
    // Under the gate's sharded check-tests concurrency, sibling tests sharing
    // the run database can hold a blocking transaction (catalog DDL, temp
    // tables, a transaction with no other-schema relation lock) across the
    // test's appends, so the events become visible only once that transaction
    // finishes. Wait for the log's own visibility signal instead of assuming
    // immediate visibility; the recovery assertions still require replaying
    // every appended event.
    fn wait_visible(store: &spawn_postgres::PostgresStore, expected: usize) {
        use spawn_core::event::GlobalPosition;
        use spawn_core::port::{EventLog, READ_BATCH};
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            let visible = store
                .read_global(GlobalPosition(0), READ_BATCH)
                .unwrap()
                .len();
            if visible >= expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "only {visible} of {expected} appended events became watermark-visible within 60s"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_backend_gone(client: &mut postgres::Client, pid: i32) {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            let alive: bool = client
                .query_one(
                    "select exists (select 1 from pg_stat_activity where pid = $1)",
                    &[&pid],
                )
                .unwrap()
                .get(0);
            if !alive {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "terminated bridge backend {pid} did not exit within 60s"
            );
            std::thread::sleep(Duration::from_millis(10));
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
        wait_visible(&store, 300);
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
        cfg.lease_recovery = super::LeaseRecovery::TakeOver;
        let mut rt = super::Runtime::recovered(
            spawn_core::bridge::Bridge::new(shared.clone(), store.clone(), mem.clone(), mem, cfg),
            spawn_core::observe::Observer::new(shared),
            store.clone(),
        )
        .unwrap();
        assert!(log.records.swap(0, std::sync::atomic::Ordering::SeqCst) >= 300);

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
        assert_eq!(lost.len(), 1, "recovered bridge must hold exactly one lock");
        assert_eq!(
            checked(&mut client),
            (Some(lost[0]), true),
            "Runtime::recovered must vouch recovered engines immediately before the first poll"
        );
        rt.bridge.poll().unwrap();
        assert_eq!(checked(&mut client), (Some(lost[0]), true));
        client
            .execute("select pg_terminate_backend($1)", &[&lost[0]])
            .unwrap();
        wait_backend_gone(&mut client, lost[0]);
        assert!(rt.bridge.work().is_err());
        rt.reconnect().unwrap();
        let held = holders(&mut client);
        assert!(held.len() == 1 && held != lost && checked(&mut client) == (None, false));
        append(2);
        wait_visible(&store, 302);
        rt.bridge.poll().unwrap();
        rt.observer.tick().unwrap();
        assert!((2..20).contains(&log.records.swap(0, std::sync::atomic::Ordering::SeqCst)));
        assert_eq!(checked(&mut client), (Some(held[0]), true));
    }

    #[test]
    fn gateway_routing_env_forwards_only_non_secret_keys() {
        let vars = env(&[
            ("SPAWN_GRADING_REPROBE_SECS", "3600"),
            ("SPAWN_AXIS_CLASSIFIER_MODE", "auto"),
            (
                "SPAWN_AXIS_CLASSIFIER_BASE_URL",
                "https://api.deepseek.com/anthropic",
            ),
            ("SPAWN_AXIS_CLASSIFIER_MODEL", "deepseek-chat"),
            (
                "SPAWN_AXIS_CLASSIFIER_TOKEN_FILE",
                "/run/user/1000/keep/static/deepseek.api-key",
            ),
            ("SPAWN_AXIS_CLASSIFIER_SETTINGS", ""),
            ("SPAWN_AXIS_CLASSIFIER_STATE_FILE", "/tmp/state.json"),
            ("SPAWN_AXIS_CLASSIFIER_COOLDOWN_SECS", "3600"),
            (
                "SPAWN_AXIS_CLASSIFIER_FALLBACK_1_BASE_URL",
                "http://127.0.0.1:18080",
            ),
            ("SPAWN_AXIS_CLASSIFIER_FALLBACK_1_MODEL", "m1"),
            (
                "SPAWN_AXIS_CLASSIFIER_FALLBACK_1_TOKEN_FILE",
                "/run/user/1000/keep/static/fb1.key",
            ),
            (
                "SPAWN_AXIS_CLASSIFIER_FALLBACK_8_BASE_URL",
                "http://127.0.0.1:18088",
            ),
            ("SPAWN_AXIS_CLASSIFIER_FALLBACK_8_MODEL", "m8"),
            (
                "SPAWN_AXIS_CLASSIFIER_FALLBACK_8_TOKEN_FILE",
                "/run/user/1000/keep/static/fb8.key",
            ),
            ("SPAWN_AXIS_CLASSIFIER_FALLBACK_9_MODEL", "m9"),
            ("SPAWN_AXIS_CLASSIFIER_TOKEN", "secret-inline"),
            ("SPAWN_AXIS_CLASSIFIER_API_KEY", "secret-inline"),
            ("SPAWN_AXIS_CLASSIFIER_FALLBACK_1_TOKEN", "secret-inline"),
            ("SPAWN_AXIS_CLASSIFIER_FALLBACK_1_API_KEY", "secret-inline"),
            ("SPAWN_SERVE_TOKEN", "secret-serve"),
        ]);
        let pairs = gateway_routing_env(&vars);
        let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys.len(), 13);
        assert!(keys.contains(&"SPAWN_GRADING_REPROBE_SECS"));
        assert!(keys.contains(&"SPAWN_AXIS_CLASSIFIER_FALLBACK_1_TOKEN_FILE"));
        assert!(keys.contains(&"SPAWN_AXIS_CLASSIFIER_FALLBACK_8_TOKEN_FILE"));
        for denied in [
            "SPAWN_AXIS_CLASSIFIER_SETTINGS",
            "SPAWN_AXIS_CLASSIFIER_FALLBACK_9_MODEL",
            "SPAWN_AXIS_CLASSIFIER_TOKEN",
            "SPAWN_AXIS_CLASSIFIER_API_KEY",
            "SPAWN_AXIS_CLASSIFIER_FALLBACK_1_TOKEN",
            "SPAWN_AXIS_CLASSIFIER_FALLBACK_1_API_KEY",
            "SPAWN_SERVE_TOKEN",
        ] {
            assert!(!keys.contains(&denied), "must not forward {denied}");
        }
    }
}
