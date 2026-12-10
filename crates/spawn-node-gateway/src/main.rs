//! `spawn-node-gateway`: configured by its environment (see
//! `spawn_node_gateway::config`), serves until SIGTERM drains it.
//!
//! Under `spawn-node-gateway.socket` it serves the socket systemd passes
//! (`LISTEN_FDS`; on another address than `SPAWN_NODE_GATEWAY_LISTEN` it
//! exits 78), so a restart refuses no node: a node connecting meanwhile
//! waits in the socket's queue (deploy/systemd/README.md). SIGTERM or SIGINT
//! drains ([`spawn_node_gateway::http::Server::drain`], at most `DRAIN`)
//! and exits 0; a second one exits at once. SIGHUP reloads the pacing
//! allowances ([`spawn_node_gateway::reload`]) on a thread of their own, so
//! a reload that stalls reading its file never holds the drain.
//!
//! With `SPAWN_NODE_GATEWAY_ADMIN_LISTEN` (loopback only) and its token file
//! it also serves the admin bridge ([`spawn_node_gateway::admin`]) on that
//! second listener, bound here (never socket-activated), and drains it
//! with the first.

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
use spawn_node_gateway::config::AdminConfig;
use spawn_node_gateway::config::{CREDENTIAL_EXIT_CODE, ConfigError, ENV_LISTEN};
use spawn_node_gateway::http::Server;
use spawn_node_gateway::s3_offload::{S3Credentials, S3Offload};
use spawn_node_gateway::{
    Config, Gateway, Settings, StagingLimits, primary, reload, spawn, system_clock,
};
use spawn_postgres::{ConnectOptions, PostgresStore};

/// A ledger statement (and a connect) gives up after this.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest a drain waits for the connections taken: twice a
/// statement's timeout, well inside the unit's `TimeoutStopSec=` (20 s).
const DRAIN: Duration = Duration::from_secs(10);

/// How often the main thread looks at the signal flags.
const LOOK: Duration = Duration::from_millis(100);

fn main() -> ExitCode {
    // Issue #444: redacted server-error spool + panic note hook for the
    // gateway's request boundary (see `http::connection`).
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

/// The configuration of this process's environment, with `file`'s values
/// (a reload's: the unit's environment file read again) over it.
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

fn run() -> Result<(), ConfigError> {
    // First, while no thread runs: taking it unsets `LISTEN_FDS`.
    let mut sockets = listenfd::ListenFd::from_env();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "usage: spawn-node-gateway [--public-prefix /path]\n\
             environment: SPAWN_NODE_GATEWAY_DATABASE_URL (or $CREDENTIALS_DIRECTORY/spawn-node-gateway.database-url), \
             SPAWN_NODE_GATEWAY_KEY_FILE, SPAWN_NODE_ARTIFACTS, SPAWN_NODE_RESULTS (required); \
             SPAWN_NODE_GATEWAY_LISTEN (127.0.0.1:18096), SPAWN_NODE_GATEWAY_CELLS (c0), SPAWN_NODE_GATEWAY_PUBLIC_PREFIX, SPAWN_NODE_GATEWAY_WORKERS (64), SPAWN_NODE_GATEWAY_DB_POOL (6), SPAWN_NODE_GATEWAY_API_PER_WINDOW (200), SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW (2000), SPAWN_RELOAD_FILE (read again on SIGHUP); \
             SPAWN_NODE_GATEWAY_ADMIN_LISTEN (loopback) with SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE (the admin bridge, both or neither); \
             SPAWN_NODE_ARTIFACTS_S3_ENDPOINT, SPAWN_NODE_ARTIFACTS_S3_BUCKET, and $CREDENTIALS_DIRECTORY/artifacts-s3.credentials or SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE (opt-in S3/R2/COS offload)"
        );
        return Ok(());
    }
    let config = load_process_config(&args, &BTreeMap::new())?;
    let fail = |message: String| ConfigError {
        message,
        exit_code: 1,
    };
    // The admin token first: a bad token file refuses the start before any
    // port is taken.
    let admin_token = config
        .admin
        .as_ref()
        .map(|admin| AdminToken::load(&admin.token_file))
        .transpose()
        .map_err(|message| ConfigError {
            message,
            exit_code: CREDENTIAL_EXIT_CODE,
        })?;
    let s3_offload = load_s3_offload(&config)?;
    let key = primary::load_or_create(&config.key_file).map_err(fail)?;
    std::fs::create_dir_all(&config.results)
        .map_err(|error| fail(format!("{}: {error}", config.results.display())))?;
    if !config.artifacts.is_dir() {
        eprintln!(
            "spawn-node-gateway: warning: {} is not a directory yet",
            config.artifacts.display()
        );
    }
    let url = config.database_url.clone();
    let passfile = config.passfile.clone();
    // The results spool's lock before anything of it is touched: a second
    // gateway over the same directory (another port, with or without the
    // admin bridge) stops here, before it sweeps a live upload's parts.
    let gateway = Arc::new(
        Gateway::new(Settings {
            primary: key,
            cells: config.cells.clone(),
            public_prefix: config.public_prefix.clone(),
            artifacts: config.artifacts.clone(),
            results: config.results.clone(),
            cas_dir: config.cas_dir.clone(),
            staging_limits: StagingLimits::default(),
            s3_offload: s3_offload.clone(),
            clock: system_clock(),
            connector: Arc::new(move || {
                PostgresStore::connect_with_options(
                    &url,
                    &ConnectOptions {
                        passfile: passfile.clone(),
                        statement_timeout: Some(STATEMENT_TIMEOUT),
                    },
                )
                .map_err(|error| error.to_string())
            }),
            db_pool: config.db_pool,
        })
        .map_err(|error| {
            fail(format!(
                "results spool {}: {error}",
                config.results.display()
            ))
        })?,
    );
    gateway.set_rates(config.rates);
    let listener = take_or_bind(&mut sockets, config.listen)?;
    let server =
        spawn(listener, &gateway, config.workers).map_err(|error| fail(error.to_string()))?;
    // The scratch lock lives as long as this function: until the drain
    // is over.
    let (admin_server, _scratch_lock) = match (&config.admin, admin_token) {
        (Some(settings), Some(token)) => {
            let (server, lock) =
                start_admin(settings, &config, token, &gateway, s3_offload.clone())?;
            (Some(server), Some(lock))
        }
        _ => (None, None),
    };
    log_s3_offload(s3_offload.as_deref());
    let addr = server.addr();
    let primary = gateway.primary_key();
    eprintln!(
        "spawn-node-gateway: listening on {addr} (cells {}, workers {}, db_pool {}, primary key {} ({}))",
        config.cells.join(","),
        config.workers,
        config.db_pool,
        primary.key_id(),
        primary.to_b64u()
    );
    serve_until_drained(server, admin_server, &gateway, config, args)
}

fn load_s3_offload(config: &Config) -> Result<Option<Arc<S3Offload>>, ConfigError> {
    config
        .s3_offload
        .as_ref()
        .map(|s3_cfg| {
            let creds =
                S3Credentials::load(&s3_cfg.credentials_file).map_err(|message| ConfigError {
                    message,
                    exit_code: CREDENTIAL_EXIT_CODE,
                })?;
            Ok(Arc::new(S3Offload::new(
                s3_cfg.clone(),
                creds,
                config.artifacts.clone(),
            )))
        })
        .transpose()
}

fn log_s3_offload(s3_offload: Option<&S3Offload>) {
    if let Some(s3) = s3_offload {
        let cfg = s3.config();
        eprintln!(
            "spawn-node-gateway: s3 offload enabled (endpoint {}, bucket {}, prefix {}, ttl {}s, min_bytes {})",
            cfg.endpoint, cfg.bucket, cfg.prefix, cfg.presign_ttl_secs, cfg.min_bytes
        );
    }
}

/// The admin bridge on its own loopback listener, over the gateway's
/// directories and respecting its uploads in flight. Its port is bound
/// first, then its scratch directory claimed ([`admin::claim_scratch`]:
/// another gateway's bridge holding it refuses this start, nothing
/// touched), and only then is what a crash left there swept. The lock is
/// returned, to be held while the bridge serves.
fn start_admin(
    settings: &AdminConfig,
    config: &Config,
    token: AdminToken,
    gateway: &Gateway,
    s3_offload: Option<Arc<S3Offload>>,
) -> Result<(Server, admin::ScratchLock), ConfigError> {
    let fail = |message: String| ConfigError {
        message,
        exit_code: 1,
    };
    let listener = TcpListener::bind(settings.listen)
        .map_err(|error| fail(format!("admin bridge on {}: {error}", settings.listen)))?;
    let (lock, swept) = admin::claim_scratch(&config.artifacts).map_err(|error| {
        fail(format!(
            "admin bridge: {} not claimed: {error}",
            config.artifacts.display()
        ))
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
        admin::spawn(listener, &bridge).map_err(|error| fail(format!("admin bridge: {error}")))?;
    eprintln!(
        "spawn-node-gateway: admin bridge on {} (loopback only, bearer token)",
        server.addr()
    );
    Ok((server, lock))
}

/// Answer signals until a stop (module doc), then drain `server`. `config`
/// is the configuration in force; a SIGHUP reload swaps its allowances, on
/// its own thread ([`reload::watch`]), while this one waits for the stop.
fn serve_until_drained(
    server: Server,
    admin_server: Option<Server>,
    gateway: &Arc<Gateway>,
    config: Config,
    args: Vec<String>,
) -> Result<(), ConfigError> {
    let stop = Arc::new(AtomicBool::new(false));
    let hangup = Arc::new(AtomicBool::new(false));
    let signals = |error: std::io::Error| ConfigError {
        message: format!("signal handlers: {error}"),
        exit_code: 1,
    };
    for signal in [SIGTERM, SIGINT] {
        // First, so it sees the flag as the previous signal left it: a
        // second stop exits at once.
        signal_hook::flag::register_conditional_shutdown(signal, 1, Arc::clone(&stop))
            .map_err(signals)?;
        signal_hook::flag::register(signal, Arc::clone(&stop)).map_err(signals)?;
    }
    signal_hook::flag::register(SIGHUP, Arc::clone(&hangup)).map_err(signals)?;
    let notify = Notify::new(config.notify_socket.as_deref().map(OsStr::new));
    // READY=1 once the reloads are answered too: a gateway that cannot
    // start its reload thread exits before it says it serves.
    reload::watch(
        reload::Live::new(config),
        Arc::clone(gateway),
        hangup,
        Arc::clone(&stop),
        notify.clone(),
        move |file| load_process_config(&args, file),
    )
    .map_err(|error| ConfigError {
        message: format!("no thread for reloads: {error}"),
        exit_code: 1,
    })?;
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
    // The admin bridge and terminal bridge drain alongside, within the same grace.
    let terminal_bridge = gateway.terminal_bridge();
    let bridge_drain = std::thread::spawn(move || terminal_bridge.drain(DRAIN));
    let admin_drain = admin_server.map(|admin| std::thread::spawn(move || admin.drain(DRAIN)));
    let public_drained = server.drain(DRAIN);
    let admin_drained = admin_drain.is_none_or(|drain| drain.join().unwrap_or(false));
    let _ = bridge_drain.join();
    let words = if public_drained && admin_drained {
        "drained: every connection taken was served"
    } else {
        "drained: the grace passed with connections still open"
    };
    eprintln!("spawn-node-gateway: {words}; exiting");
    Ok(())
}

/// The socket systemd passed (`spawn-node-gateway.socket`), which must be
/// on `listen`, the configured address (else 78: the unit does not restart
/// into a socket nobody meant), or else `listen` bound here.
fn take_or_bind(
    sockets: &mut listenfd::ListenFd,
    listen: SocketAddr,
) -> Result<TcpListener, ConfigError> {
    let refuse = |message: String| ConfigError {
        message,
        exit_code: CREDENTIAL_EXIT_CODE,
    };
    match sockets.take_tcp_listener(0) {
        Ok(Some(listener)) => {
            let local = listener
                .local_addr()
                .map_err(|error| refuse(format!("the socket systemd passed: {error}")))?;
            if local == listen {
                eprintln!(
                    "spawn-node-gateway: on the socket systemd passed (spawn-node-gateway.socket): \
                     a restart refuses no node"
                );
                Ok(listener)
            } else {
                Err(refuse(format!(
                    "spawn-node-gateway.socket listens on {local}, but {ENV_LISTEN} is {listen}: \
                     make the two the same (deploy/systemd/README.md)"
                )))
            }
        }
        Ok(None) => TcpListener::bind(listen).map_err(|error| ConfigError {
            message: format!("listen on {listen}: {error}"),
            exit_code: 1,
        }),
        Err(error) => Err(refuse(format!("the socket systemd passed: {error}"))),
    }
}
