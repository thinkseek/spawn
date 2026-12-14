//! The gateway's configuration, from its environment (and
//! `--public-prefix`, which overrides the variable):
//!
//! | variable | default | |
//! | --- | --- | --- |
//! | `SPAWN_NODE_GATEWAY_DATABASE_URL` | required | the restricted `spawn_node_gateway` login's URL |
//! | `SPAWN_NODE_GATEWAY_KEY_FILE` | required | the primary's PKCS#8 Ed25519 key (0600; made when absent) |
//! | `SPAWN_NODE_GATEWAY_LISTEN` | `127.0.0.1:18096` | the address served |
//! | `SPAWN_NODE_ARTIFACTS` | required | `<algo>/<2 hex>/<hex>` and `registry-manifest.json` |
//! | `SPAWN_NODE_RESULTS` | required | `<job>.<epoch>/{log,meta.json}` |
//! | `SPAWN_NODE_GATEWAY_CELLS` | `c0` | the cells served, comma separated |
//! | `SPAWN_NODE_GATEWAY_PUBLIC_PREFIX` | empty | a path prefix a reverse proxy keeps |
//! | `SPAWN_NODE_GATEWAY_WORKERS` | `64` | bounded HTTP worker threads |
//! | `SPAWN_NODE_GATEWAY_DB_POOL` | `6` | bounded shared PostgreSQL connections the workers borrow per ledger call |
//! | `SPAWN_NODE_GATEWAY_API_PER_WINDOW` | `200` | API requests per 10 s, per source and per node (SIGHUP reloads it) |
//! | `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW` | `2000` | artifact and batch/CAS GETs per 10 s (SIGHUP reloads it) |
//! | `SPAWN_RELOAD_FILE` | unset | the environment file a SIGHUP reads again (the unit's `EnvironmentFile=`) |
//! | `SPAWN_NODE_GATEWAY_ADMIN_LISTEN` | unset | the loopback admin bridge's address ([`crate::admin`]); loopback only |
//! | `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` | unset | its bearer token's file (0400/0600, at least 16 bytes); set with the listen address or not at all |
//!
//! A SIGHUP changes the two allowances only: any other setting a reload
//! finds changed refuses it ([`crate::config::Config::immutable_changes`],
//! [`crate::reload`]).

use std::ffi::OsStr;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use crate::dbpool::DEFAULT_DB_POOL;
use crate::limits::{API_PER_WINDOW, ARTIFACT_PER_WINDOW, Rates};
use crate::s3_offload::S3OffloadConfig;

/// Environment variable holding the systemd `LoadCredential=` runtime directory.
pub const ENV_CREDENTIALS_DIRECTORY: &str = "CREDENTIALS_DIRECTORY";
/// Keep credential file ID for the restricted `spawn_node_gateway` PostgreSQL URL.
pub const CREDENTIAL_DATABASE_URL: &str = "spawn-node-gateway.database-url";
/// Exit status (`EX_CONFIG`) returned when a Keep credential file fails validation.
pub const CREDENTIAL_EXIT_CODE: u8 = 78;

/// Configuration error carrying a process exit status (`78` on Keep credential faults, `1` otherwise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// Human-readable error diagnostic (never contains secret bytes).
    pub message: String,
    /// Exit status code for the gateway process.
    pub exit_code: u8,
}

/// Environment variable holding the restricted `spawn_node_gateway` PostgreSQL connection URL.
pub const ENV_DATABASE_URL: &str = "SPAWN_NODE_GATEWAY_DATABASE_URL";
/// Environment variable holding the path to the primary's PKCS#8 Ed25519 key file.
pub const ENV_KEY_FILE: &str = "SPAWN_NODE_GATEWAY_KEY_FILE";
/// Environment variable overriding the HTTP listen socket address.
pub const ENV_LISTEN: &str = "SPAWN_NODE_GATEWAY_LISTEN";
/// Environment variable holding the artifact storage root directory.
pub const ENV_ARTIFACTS: &str = "SPAWN_NODE_ARTIFACTS";
/// Environment variable holding the job result directory.
pub const ENV_RESULTS: &str = "SPAWN_NODE_RESULTS";
/// Optional D6 CAS root directory for cross-host sync (`SPAWN_NODE_GATEWAY_CAS_DIR`).
pub const ENV_CAS_DIR: &str = "SPAWN_NODE_GATEWAY_CAS_DIR";
/// Environment variable listing the comma-separated cell names served by this gateway.
pub const ENV_CELLS: &str = "SPAWN_NODE_GATEWAY_CELLS";
/// Environment variable setting an optional reverse-proxy URL path prefix.
pub const ENV_PUBLIC_PREFIX: &str = "SPAWN_NODE_GATEWAY_PUBLIC_PREFIX";
/// Environment variable overriding the worker thread count.
pub const ENV_WORKERS: &str = "SPAWN_NODE_GATEWAY_WORKERS";
/// Environment variable overriding the shared PostgreSQL pool size.
pub const ENV_DB_POOL: &str = "SPAWN_NODE_GATEWAY_DB_POOL";
/// Environment variable setting the API requests per window
/// ([`crate::limits::Rates::api`]).
pub const ENV_API_PER_WINDOW: &str = "SPAWN_NODE_GATEWAY_API_PER_WINDOW";
/// Environment variable setting the artifact GETs per window
/// ([`crate::limits::Rates::artifact`]).
pub const ENV_ARTIFACT_PER_WINDOW: &str = "SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW";
/// Environment variable naming the file a SIGHUP reload reads again.
pub const ENV_RELOAD_FILE: &str = "SPAWN_RELOAD_FILE";
/// Environment variable systemd sets to its notification socket (sd_notify(3)).
pub const ENV_NOTIFY_SOCKET: &str = "NOTIFY_SOCKET";
/// Environment variable naming the admin bridge's loopback address
/// ([`crate::admin`]); set together with [`ENV_ADMIN_TOKEN_FILE`] or not at all.
pub const ENV_ADMIN_LISTEN: &str = "SPAWN_NODE_GATEWAY_ADMIN_LISTEN";
/// Environment variable naming the admin bridge's bearer token file.
pub const ENV_ADMIN_TOKEN_FILE: &str = "SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE";
/// The largest allowance per window a setting may give.
pub const MAX_PER_WINDOW: u32 = 100_000;

/// Default listen socket address when [`ENV_LISTEN`] is unset.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18096";
/// Default cell name when [`ENV_CELLS`] is unset.
pub const DEFAULT_CELL: &str = "c0";
/// Default worker thread count for the `spawn-cas-batch-v1` throughput
/// target: 64 synchronous HTTP workers sharing one bounded DB pool.
pub const DEFAULT_WORKERS: usize = 64;

/// The loopback admin bridge ([`crate::admin`]): where it listens (a
/// loopback address, checked) and the file of its bearer token (read at
/// start, never printed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminConfig {
    /// A loopback socket address, never a public one.
    pub listen: SocketAddr,
    /// An absolute path to the token file.
    pub token_file: PathBuf,
}

/// Everything the gateway reads at start.
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// Never printed: it holds the login's password.
    pub database_url: String,
    /// Path to the primary's PKCS#8 Ed25519 key file.
    pub key_file: PathBuf,
    /// TCP socket address the HTTP server binds to.
    pub listen: SocketAddr,
    /// Root directory storing content-addressed artifact blobs and manifests.
    pub artifacts: PathBuf,
    /// Directory storing execution log and metadata files.
    pub results: PathBuf,
    /// Optional D6 CAS root directory enabling cross-host CAS sync and checkpoints.
    pub cas_dir: Option<PathBuf>,
    /// Cell identifiers served by this gateway instance.
    pub cells: Vec<String>,
    /// Empty, or `/` and path characters without a trailing `/`.
    pub public_prefix: String,
    /// Number of synchronous worker threads.
    pub workers: usize,
    /// Bounded shared PostgreSQL connection pool size (connections are
    /// borrowed per ledger call, not pinned to a worker).
    pub db_pool: usize,
    /// Optional libpq passfile path resolved from `PGPASSFILE` or `$HOME/.pgpass`.
    pub passfile: Option<PathBuf>,
    /// The pacing allowances: the only settings a SIGHUP reload changes.
    pub rates: Rates,
    /// The environment file a SIGHUP reload reads again, if one is named.
    pub reload_file: Option<PathBuf>,
    /// The service manager's notification socket, if systemd set one.
    pub notify_socket: Option<String>,
    /// The loopback admin bridge, when configured.
    pub admin: Option<AdminConfig>,
    /// Opt-in S3/R2/COS artifact offload configuration, when enabled.
    pub s3_offload: Option<S3OffloadConfig>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("database_url", &"<hidden>")
            .field("key_file", &self.key_file)
            .field("listen", &self.listen)
            .field("artifacts", &self.artifacts)
            .field("results", &self.results)
            .field("cas_dir", &self.cas_dir)
            .field("cells", &self.cells)
            .field("public_prefix", &self.public_prefix)
            .field("workers", &self.workers)
            .field("db_pool", &self.db_pool)
            .field("passfile", &self.passfile)
            .field("rates", &self.rates)
            .field("reload_file", &self.reload_file)
            .field("notify_socket", &self.notify_socket)
            .field("admin", &self.admin)
            .field("s3_offload", &self.s3_offload)
            .finish()
    }
}

impl Config {
    /// The configuration of `env` (a variable's value by name) and the
    /// command line's arguments after the program name.
    pub fn from_env(env: impl Fn(&str) -> Option<String>, args: &[String]) -> Result<Self, String> {
        Self::parse_with_db_override(env, None, args)
    }

    /// Parse gateway configuration using `env` and `args`, preferring a Keep
    /// `$CREDENTIALS_DIRECTORY/spawn-node-gateway.database-url` file when present.
    ///
    /// If `$CREDENTIALS_DIRECTORY/spawn-node-gateway.database-url` exists and is
    /// empty, unreadable, non-UTF-8, group/world-accessible, contains embedded
    /// newlines/NULs, or is a symlink, this fails closed with [`CREDENTIAL_EXIT_CODE`]
    /// (`78`) without falling back to [`ENV_DATABASE_URL`].
    pub fn from_env_with_credentials(
        env: impl Fn(&str) -> Option<String>,
        args: &[String],
    ) -> Result<Self, ConfigError> {
        let db_override =
            match env(ENV_CREDENTIALS_DIRECTORY).filter(|dir| !dir.trim().is_empty()) {
                Some(dir) => read_credential_value(Path::new(&dir), CREDENTIAL_DATABASE_URL)
                    .map_err(|message| ConfigError {
                        message,
                        exit_code: CREDENTIAL_EXIT_CODE,
                    })?,
                None => None,
            };
        Self::parse_with_db_override(env, db_override, args).map_err(|message| ConfigError {
            message,
            exit_code: 1,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn parse_with_db_override(
        env: impl Fn(&str) -> Option<String>,
        db_override: Option<String>,
        args: &[String],
    ) -> Result<Self, String> {
        let required = |name: &str| {
            env(name)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} is not set"))
        };
        let database_url = match db_override {
            Some(url) => url,
            None => required(ENV_DATABASE_URL)?,
        };
        let mut public_prefix = env(ENV_PUBLIC_PREFIX).unwrap_or_default();
        let mut cas_dir = env(ENV_CAS_DIR)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            if let Some(value) = arg.strip_prefix("--public-prefix=") {
                public_prefix = value.to_string();
            } else if arg == "--public-prefix" {
                rest.next()
                    .ok_or("--public-prefix needs a value")?
                    .clone_into(&mut public_prefix);
            } else if let Some(value) = arg.strip_prefix("--cas-dir=") {
                cas_dir = (!value.is_empty()).then(|| PathBuf::from(value));
            } else if arg == "--cas-dir" {
                let value = rest.next().ok_or("--cas-dir needs a value")?;
                cas_dir = (!value.is_empty()).then(|| PathBuf::from(value));
            } else {
                return Err(format!(
                    "unknown argument {arg:?} (only --public-prefix, --cas-dir)"
                ));
            }
        }
        let listen = env(ENV_LISTEN)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_LISTEN.to_string());
        let listen = listen
            .parse()
            .map_err(|_| format!("{ENV_LISTEN} is not host:port"))?;
        let cells: Vec<String> = env(ENV_CELLS)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_CELL.to_string())
            .split(',')
            .map(|cell| cell.trim().to_string())
            .collect();
        if cells.iter().any(|cell| !is_cell_id(cell)) {
            return Err(format!(
                "{ENV_CELLS}: a cell id is 1 to 64 of a-z A-Z 0-9 . _ -"
            ));
        }
        let workers = match env(ENV_WORKERS) {
            None => DEFAULT_WORKERS,
            Some(raw) => raw
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|value| *value >= 1)
                .ok_or_else(|| format!("{ENV_WORKERS} must be an integer >= 1"))?,
        };
        let db_pool = match env(ENV_DB_POOL) {
            None => DEFAULT_DB_POOL,
            Some(raw) => raw
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|value| *value >= 1)
                .ok_or_else(|| format!("{ENV_DB_POOL} must be an integer >= 1"))?,
        };
        let rates = Rates {
            api: per_window(&env, ENV_API_PER_WINDOW, API_PER_WINDOW)?,
            artifact: per_window(&env, ENV_ARTIFACT_PER_WINDOW, ARTIFACT_PER_WINDOW)?,
        };
        let pgpassfile = env("PGPASSFILE");
        let home = env("HOME");
        let passfile = spawn_postgres::resolve_passfile_path(
            pgpassfile.as_deref().map(OsStr::new),
            home.as_deref().map(OsStr::new),
        );
        let admin = admin_config(&env)?;
        let s3_offload = S3OffloadConfig::from_env(&env)?;
        // The admin bridge opens the artifacts' root without following a
        // symlink: with it on, the path must name the directory itself. A
        // gateway without it takes the path as ever.
        let artifacts = PathBuf::from(required(ENV_ARTIFACTS)?);
        if admin.is_some() {
            plain_artifacts_dir(&artifacts)?;
        }
        Ok(Self {
            database_url,
            key_file: required(ENV_KEY_FILE)?.into(),
            listen,
            artifacts,
            results: required(ENV_RESULTS)?.into(),
            cas_dir,
            cells,
            public_prefix: normalize_prefix(&public_prefix)?,
            workers,
            db_pool,
            passfile,
            rates,
            reload_file: env(ENV_RELOAD_FILE)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            notify_socket: env(ENV_NOTIFY_SOCKET).filter(|value| !value.is_empty()),
            admin,
            s3_offload,
        })
    }

    /// The settings `next` (a reload's) changes that only a restart may
    /// change: their variables' names, never their values. The allowances
    /// ([`Config::rates`]) change in place; the process's own plumbing (the
    /// reload file, the manager's socket) is not compared.
    pub fn immutable_changes(&self, next: &Config) -> Vec<&'static str> {
        let mut changed: Vec<&'static str> = [
            (ENV_DATABASE_URL, self.database_url != next.database_url),
            (ENV_KEY_FILE, self.key_file != next.key_file),
            (ENV_LISTEN, self.listen != next.listen),
            (ENV_ARTIFACTS, self.artifacts != next.artifacts),
            (ENV_RESULTS, self.results != next.results),
            (ENV_CAS_DIR, self.cas_dir != next.cas_dir),
            (ENV_CELLS, self.cells != next.cells),
            (ENV_PUBLIC_PREFIX, self.public_prefix != next.public_prefix),
            (ENV_WORKERS, self.workers != next.workers),
            (ENV_DB_POOL, self.db_pool != next.db_pool),
            ("PGPASSFILE", self.passfile != next.passfile),
            (
                ENV_ADMIN_LISTEN,
                self.admin.as_ref().map(|admin| admin.listen)
                    != next.admin.as_ref().map(|admin| admin.listen),
            ),
            (
                ENV_ADMIN_TOKEN_FILE,
                self.admin.as_ref().map(|admin| &admin.token_file)
                    != next.admin.as_ref().map(|admin| &admin.token_file),
            ),
        ]
        .into_iter()
        .filter_map(|(name, changed)| changed.then_some(name))
        .collect();
        changed.extend(S3OffloadConfig::changed_env_keys(
            self.s3_offload.as_ref(),
            next.s3_offload.as_ref(),
        ));
        changed
    }
}

/// The admin bridge of `env`: neither variable set (or both empty) is no
/// bridge; exactly one set is refused; the address must be loopback (the
/// bridge is never exposed beyond this host) and the token file absolute.
/// Errors name the variables, never the token.
fn admin_config(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<AdminConfig>, String> {
    let set = |name: &str| env(name).filter(|value| !value.trim().is_empty());
    match (set(ENV_ADMIN_LISTEN), set(ENV_ADMIN_TOKEN_FILE)) {
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(format!(
            "{ENV_ADMIN_LISTEN} and {ENV_ADMIN_TOKEN_FILE} go together: set both or neither"
        )),
        (Some(listen), Some(token_file)) => {
            let listen: SocketAddr = listen
                .trim()
                .parse()
                .map_err(|_| format!("{ENV_ADMIN_LISTEN} is not host:port"))?;
            if !listen.ip().is_loopback() {
                return Err(format!(
                    "{ENV_ADMIN_LISTEN} must be a loopback address (127.0.0.0/8 or [::1]), \
                     not {}: the admin bridge is never exposed",
                    listen.ip()
                ));
            }
            let token_file = PathBuf::from(token_file.trim());
            if !token_file.is_absolute() {
                return Err(format!("{ENV_ADMIN_TOKEN_FILE} must be an absolute path"));
            }
            Ok(Some(AdminConfig { listen, token_file }))
        }
    }
}

/// `name`'s allowance per window, from 1 to [`MAX_PER_WINDOW`]; `default`
/// when unset. The error names the variable, never its value.
fn per_window(
    env: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: u32,
) -> Result<u32, String> {
    let Some(raw) = env(name).filter(|value| !value.trim().is_empty()) else {
        return Ok(default);
    };
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|value| (1..=MAX_PER_WINDOW).contains(value))
        .ok_or_else(|| format!("{name} must be a whole number from 1 to {MAX_PER_WINDOW}"))
}

fn read_credential_value(cred_dir: &Path, id: &str) -> Result<Option<String>, String> {
    let path = cred_dir.join(id);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("credential {id}: {error}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("credential {id} must be a regular file"));
    }
    if meta.len() == 0 {
        return Err(format!("credential {id} is empty"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(format!(
                "credential {id} has mode {mode:o}: must be 0400 or 0600"
            ));
        }
    }
    let bytes = fs::read(&path).map_err(|error| format!("credential {id}: {error}"))?;
    let raw =
        String::from_utf8(bytes).map_err(|_| format!("credential {id} is not valid UTF-8"))?;
    let trimmed = if let Some(rest) = raw.strip_suffix('\n') {
        rest.strip_suffix('\r').unwrap_or(rest)
    } else {
        &raw
    };
    if trimmed.is_empty() {
        return Err(format!("credential {id} is empty"));
    }
    if trimmed.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "credential {id} contains embedded newline or NUL byte"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn is_cell_id(cell: &str) -> bool {
    (1..=64).contains(&cell.len())
        && cell
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// With the admin bridge on, [`ENV_ARTIFACTS`] must name its directory
/// itself: no `.` or `..` component, no trailing `/`
/// ([`crate::admin::plain_dir`]). Its last component is opened without
/// following a symlink, which such a path would defeat (`artifacts-link/.`
/// walks the link). The error names the setting, never its value.
fn plain_artifacts_dir(path: &Path) -> Result<(), String> {
    if crate::admin::plain_dir(path) {
        Ok(())
    } else {
        Err(format!(
            "{ENV_ARTIFACTS} must name its directory itself with the admin bridge on: no `.` \
             or `..` component, no trailing /"
        ))
    }
}

/// A prefix as the gateway strips it: empty, or `/seg/seg` of the target
/// grammar's path characters, no trailing `/`, no `.` or `..` segment. Any
/// such prefix is taken, `/internal` included: the gateway strips it before
/// it refuses the admin bridge's routes ([`crate::admin::is_internal`]),
/// so the nodes' routes beneath it are served and `/internal/…` beneath it
/// is not. The error names the setting, never its value.
pub fn normalize_prefix(prefix: &str) -> Result<String, String> {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return Ok(String::new());
    }
    let ok = prefix.starts_with('/')
        && prefix.len() <= 200
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && prefix[1..]
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
    if ok {
        Ok(prefix.to_string())
    } else {
        Err(format!(
            "{ENV_PUBLIC_PREFIX} (or --public-prefix) is not /path/segments"
        ))
    }
}
