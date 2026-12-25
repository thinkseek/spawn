//! `spawn-node-gateway` binary entrypoint: socket activation, SIGHUP rate
//! reload, optional loopback admin bridge, and graceful SIGTERM/SIGINT drain.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::net::{SocketAddr, TcpListener};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use spawn_host::systemd::{Notice, Notify};
use spawn_node_gateway::admin::{self, Admin, AdminToken};
use spawn_node_gateway::config::{AdminConfig, CREDENTIAL_EXIT_CODE, ConfigError, ENV_LISTEN};
use spawn_node_gateway::http::Server;
use spawn_node_gateway::s3_offload::{S3Credentials, S3Offload};
use spawn_node_gateway::{
    Config, Gateway, Settings, StagingLimits, primary, reload, spawn, system_clock,
};
use spawn_postgres::{ConnectOptions, PostgresStore};

const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN: Duration = Duration::from_secs(10);
const LOOK: Duration = Duration::from_millis(100);
/// Bounded startup pool warm-up: the concurrent connector attempts share this
/// budget (the connector's own connect timeout is 5 s), so a busy/restarting
/// database delays readiness by at most this long before fail-closed exit.
const WARM_UP_TIMEOUT: Duration = Duration::from_secs(20);

fn main() -> ExitCode {
    spawn_core::server_error::register_compiled_build_sha(option_env!("SPAWN_BUILD_SHA"));
    spawn_core::server_error::register_compiled_build_version(option_env!("SPAWN_BUILD_VERSION"));
    spawn_core::server_error::install_default();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spawn-node-gateway: {}", error.message);
            ExitCode::from(error.exit_code)
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn load_process_config(
    args: &[String],
    file: &BTreeMap<String, String>,
) -> Result<Config, ConfigError> {
    Config::from_env_with_credentials(
        |name| file.get(name).cloned().or_else(|| std::env::var(name).ok()),
        args,
    )
}

fn cfg_err(exit_code: u8, message: String) -> ConfigError {
    ConfigError { message, exit_code }
}

fn build_gateway(
    config: &Config,
    s3_offload: Option<Arc<S3Offload>>,
) -> Result<Arc<Gateway>, ConfigError> {
    let key = primary::load_or_create(&config.key_file).map_err(|m| cfg_err(1, m))?;
    std::fs::create_dir_all(&config.results)
        .map_err(|e| cfg_err(1, format!("{}: {e}", config.results.display())))?;
    if !config.artifacts.is_dir() {
        eprintln!(
            "spawn-node-gateway: warning: {} is not a directory yet",
            config.artifacts.display()
        );
    }
    let (url, passfile) = (config.database_url.clone(), config.passfile.clone());
    let gateway = Arc::new(
        Gateway::new(Settings {
            primary: key,
            cells: config.cells.clone(),
            public_prefix: config.public_prefix.clone(),
            artifacts: config.artifacts.clone(),
            results: config.results.clone(),
            cas_dir: config.cas_dir.clone(),
            staging_limits: StagingLimits::default(),
            s3_offload,
            raw_archive_pubkey: config.raw_archive_pubkey.clone(),
            raw_sessions_dir: config.raw_sessions_dir.clone(),
            clock: system_clock(),
            connector: Arc::new(move || {
                PostgresStore::connect_with_options(
                    &url,
                    &ConnectOptions {
                        passfile: passfile.clone(),
                        statement_timeout: Some(STATEMENT_TIMEOUT),
                    },
                )
                .map_err(|e| e.to_string())
            }),
            db_pool: config.db_pool,
            db_acquire_ms: config.db_acquire_ms,
        })
        .map_err(|e| {
            cfg_err(
                1,
                format!("results spool {}: {e}", config.results.display()),
            )
        })?,
    );
    gateway.set_rates(config.rates);
    Ok(gateway)
}

fn run() -> Result<(), ConfigError> {
    let mut sockets = listenfd::ListenFd::from_env();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "usage: spawn-node-gateway [--public-prefix /path]\n\
             environment: SPAWN_NODE_GATEWAY_DATABASE_URL (or $CREDENTIALS_DIRECTORY/spawn-node-gateway.database-url), \
             SPAWN_NODE_GATEWAY_KEY_FILE, SPAWN_NODE_ARTIFACTS, SPAWN_NODE_RESULTS (required); \
             SPAWN_NODE_GATEWAY_LISTEN (127.0.0.1:18096), SPAWN_NODE_GATEWAY_CELLS (c0), SPAWN_NODE_GATEWAY_PUBLIC_PREFIX, SPAWN_NODE_GATEWAY_WORKERS (64), SPAWN_NODE_GATEWAY_DB_POOL (6), SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS (5000), SPAWN_NODE_GATEWAY_API_PER_WINDOW (200), SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW (2000), SPAWN_RELOAD_FILE (read again on SIGHUP); \
             SPAWN_NODE_GATEWAY_ADMIN_LISTEN (loopback) with SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE (the admin bridge, both or neither); \
             SPAWN_NODE_ARTIFACTS_S3_ENDPOINT, SPAWN_NODE_ARTIFACTS_S3_BUCKET, and $CREDENTIALS_DIRECTORY/artifacts-s3.credentials or SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE (opt-in S3/R2/COS offload)"
        );
        return Ok(());
    }
    let config = load_process_config(&args, &BTreeMap::new())?;
    let admin_token = config
        .admin
        .as_ref()
        .map(|a| AdminToken::load(&a.token_file))
        .transpose()
        .map_err(|m| cfg_err(CREDENTIAL_EXIT_CODE, m))?;
    let s3_offload = config
        .s3_offload
        .as_ref()
        .map(|s3_cfg| {
            let creds = S3Credentials::load(&s3_cfg.credentials_file)
                .map_err(|m| cfg_err(CREDENTIAL_EXIT_CODE, m))?;
            Ok(Arc::new(S3Offload::new(
                s3_cfg.clone(),
                creds,
                config.artifacts.clone(),
            )))
        })
        .transpose()?;
    let gateway = build_gateway(&config, s3_offload.clone())?;
    let listener = take_or_bind(&mut sockets, config.listen)?;
    // Warm the pool before the accept loop starts: right after a self-upgrade
    // the node daemons reconnect and heartbeat at once, and a cold pool would
    // make the overflow requests wait out `db_acquire_ms` and answer 503 busy.
    // A total failure exits 1 so systemd (`Restart=always`) retries after the
    // database recovers; the inherited socket keeps queuing node connections.
    let warmed = gateway
        .warm_up(WARM_UP_TIMEOUT)
        .map_err(|error| cfg_err(1, format!("database pool warm-up: {error}")))?;
    let capacity = gateway.db_pool_stats().capacity;
    eprintln!(
        "spawn-node-gateway: db pool warm-up: {warmed}/{capacity} connection(s) ready before serving"
    );
    let server =
        spawn(listener, &gateway, config.workers).map_err(|e| cfg_err(1, e.to_string()))?;
    let (admin_server, _scratch_lock) = match (&config.admin, admin_token) {
        (Some(settings), Some(token)) => {
            let (s, lock) = start_admin(settings, &config, token, &gateway, s3_offload.clone())?;
            (Some(s), Some(lock))
        }
        _ => (None, None),
    };
    if let Some(s3) = s3_offload.as_deref() {
        let cfg = s3.config();
        eprintln!(
            "spawn-node-gateway: s3 offload enabled (endpoint {}, bucket {}, prefix {}, ttl {}s, min_bytes {})",
            cfg.endpoint, cfg.bucket, cfg.prefix, cfg.presign_ttl_secs, cfg.min_bytes
        );
    }
    let primary = gateway.primary_key();
    eprintln!(
        "spawn-node-gateway: listening on {} (cells {}, workers {}, db_pool {}, db_acquire_ms {}, primary key {} ({}))",
        server.addr(),
        config.cells.join(","),
        config.workers,
        config.db_pool,
        config.db_acquire_ms,
        primary.key_id(),
        primary.to_b64u()
    );
    serve_until_drained(server, admin_server, &gateway, config, args)
}

fn start_admin(
    settings: &AdminConfig,
    config: &Config,
    token: AdminToken,
    gateway: &Gateway,
    s3_offload: Option<Arc<S3Offload>>,
) -> Result<(Server, admin::ScratchLock), ConfigError> {
    let listener = TcpListener::bind(settings.listen)
        .map_err(|e| cfg_err(1, format!("admin bridge on {}: {e}", settings.listen)))?;
    let (lock, swept) = admin::claim_scratch(&config.artifacts).map_err(|e| {
        cfg_err(
            1,
            format!(
                "admin bridge: {} not claimed: {e}",
                config.artifacts.display()
            ),
        )
    })?;
    if swept > 0 {
        eprintln!("spawn-node-gateway: admin bridge: {swept} abandoned scratch file(s) removed");
    }
    let bridge = Arc::new(
        Admin::with_bridge(
            config.artifacts.clone(),
            config.results.clone(),
            token,
            gateway.in_flight(),
            gateway.terminal_bridge(),
        )
        .with_s3_offload(s3_offload),
    );
    let server =
        admin::spawn(listener, &bridge).map_err(|e| cfg_err(1, format!("admin bridge: {e}")))?;
    eprintln!(
        "spawn-node-gateway: admin bridge on {} (loopback only, bearer token)",
        server.addr()
    );
    Ok((server, lock))
}

fn serve_until_drained(
    server: Server,
    admin_server: Option<Server>,
    gateway: &Arc<Gateway>,
    config: Config,
    args: Vec<String>,
) -> Result<(), ConfigError> {
    let (stop, hangup) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let signals = |e: std::io::Error| cfg_err(1, format!("signal handlers: {e}"));
    for signal in [SIGTERM, SIGINT] {
        signal_hook::flag::register_conditional_shutdown(signal, 1, Arc::clone(&stop))
            .map_err(signals)?;
        signal_hook::flag::register(signal, Arc::clone(&stop)).map_err(signals)?;
    }
    signal_hook::flag::register(SIGHUP, Arc::clone(&hangup)).map_err(signals)?;
    let notify = Notify::new(config.notify_socket.as_deref().map(OsStr::new));
    reload::watch(
        reload::Live::new(config),
        Arc::clone(gateway),
        hangup,
        Arc::clone(&stop),
        notify.clone(),
        move |file| load_process_config(&args, file),
    )
    .map_err(|e| cfg_err(1, format!("no thread for reloads: {e}")))?;
    notify.tell(Notice::Ready(&format!("serving on {}", server.addr())));
    while !stop.load(Ordering::Acquire) {
        std::thread::sleep(LOOK);
    }
    let words = format!(
        "draining: the connections taken served, at most {}s",
        DRAIN.as_secs()
    );
    eprintln!("spawn-node-gateway: {words}");
    notify.tell(Notice::Stopping(&words));
    let terminal_bridge = gateway.terminal_bridge();
    let bridge_drain = std::thread::spawn(move || terminal_bridge.drain(DRAIN));
    let admin_drain = admin_server.map(|a| std::thread::spawn(move || a.drain(DRAIN)));
    let public_drained = server.drain(DRAIN);
    let admin_drained = admin_drain.is_none_or(|d| d.join().unwrap_or(false));
    let _ = bridge_drain.join();
    eprintln!(
        "spawn-node-gateway: {}; exiting",
        if public_drained && admin_drained {
            "drained: every connection taken was served"
        } else {
            "drained: the grace passed with connections still open"
        }
    );
    Ok(())
}

fn take_or_bind(
    sockets: &mut listenfd::ListenFd,
    listen: SocketAddr,
) -> Result<TcpListener, ConfigError> {
    match sockets.take_tcp_listener(0) {
        Ok(Some(listener)) => {
            let local = listener.local_addr().map_err(|e| {
                cfg_err(
                    CREDENTIAL_EXIT_CODE,
                    format!("the socket systemd passed: {e}"),
                )
            })?;
            if local == listen {
                eprintln!(
                    "spawn-node-gateway: on the socket systemd passed (spawn-node-gateway.socket): a restart refuses no node"
                );
                Ok(listener)
            } else {
                Err(cfg_err(
                    CREDENTIAL_EXIT_CODE,
                    format!(
                        "spawn-node-gateway.socket listens on {local}, but {ENV_LISTEN} is {listen}: make the two the same (deploy/systemd/README.md)"
                    ),
                ))
            }
        }
        Ok(None) => {
            TcpListener::bind(listen).map_err(|e| cfg_err(1, format!("listen on {listen}: {e}")))
        }
        Err(e) => Err(cfg_err(
            CREDENTIAL_EXIT_CODE,
            format!("the socket systemd passed: {e}"),
        )),
    }
}
