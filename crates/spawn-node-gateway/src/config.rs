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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    const BASE: [(&str, &str); 4] = [
        (ENV_DATABASE_URL, "postgres://gw:pw@localhost/spawn"),
        (ENV_KEY_FILE, "/k/primary.pk8"),
        (ENV_ARTIFACTS, "/a"),
        (ENV_RESULTS, "/r"),
    ];

    /// With the admin bridge on, the artifacts' directory is named by
    /// itself: a `.` or `..` component (`artifacts-link/.` would walk a
    /// symlink the bridge opens without following) or a trailing `/` is
    /// refused. A gateway without the bridge takes such a path as ever.
    #[test]
    fn with_the_admin_bridge_the_artifacts_directory_is_named_by_itself() {
        let with = |artifacts: &'static str, admin: bool| {
            let mut pairs = BASE.to_vec();
            pairs.retain(|(name, _)| *name != ENV_ARTIFACTS);
            pairs.push((ENV_ARTIFACTS, artifacts));
            if admin {
                pairs.push((ENV_ADMIN_LISTEN, "127.0.0.1:18097"));
                pairs.push((ENV_ADMIN_TOKEN_FILE, "/t/admin.token"));
            }
            Config::from_env(env(&pairs), &[])
        };
        for path in [
            "/srv/artifacts-link/.",
            "/srv/artifacts-link/..",
            "/srv/./artifacts",
            "/srv/../artifacts",
            "/srv/artifacts/",
            "artifacts-link/.",
            "./artifacts",
            ".",
        ] {
            let error = with(path, true)
                .err()
                .unwrap_or_else(|| panic!("{path:?} taken with the bridge on"));
            assert!(error.contains(ENV_ARTIFACTS), "{path:?}: {error}");
            let config = with(path, false)
                .unwrap_or_else(|error| panic!("{path:?} refused without the bridge: {error}"));
            assert_eq!(config.artifacts, PathBuf::from(path));
        }
        assert!(with("", false).is_err() && with("", true).is_err());
        let config = with("/srv/artifacts", true).unwrap();
        assert_eq!(config.artifacts, PathBuf::from("/srv/artifacts"));
        assert!(config.admin.is_some());
    }

    #[test]
    fn defaults_and_overrides() {
        let config = Config::from_env(env(&BASE), &[]).unwrap();
        assert_eq!(config.listen, DEFAULT_LISTEN.parse().unwrap());
        assert_eq!(config.cells, ["c0"]);
        assert_eq!(config.public_prefix, "");
        assert_eq!(config.cas_dir, None);
        assert_eq!(config.workers, DEFAULT_WORKERS);
        assert_eq!(DEFAULT_WORKERS, 64);
        assert_eq!(config.db_pool, DEFAULT_DB_POOL);
        assert_eq!(DEFAULT_DB_POOL, 6);
        assert!(
            !format!("{config:?}").contains("pw@"),
            "the URL is never printed"
        );

        let mut pairs = BASE.to_vec();
        pairs.push(("PGPASSFILE", "/run/secrets/pgpass"));
        pairs.push((ENV_CELLS, "c0, c1"));
        pairs.push((ENV_PUBLIC_PREFIX, "/env"));
        pairs.push((ENV_CAS_DIR, "/var/lib/spawn/cas-env"));
        pairs.push((ENV_LISTEN, "0.0.0.0:9"));
        pairs.push((ENV_WORKERS, " 12 "));
        pairs.push((ENV_DB_POOL, " 9 "));
        let args = [
            "--public-prefix".to_string(),
            "/gw/".to_string(),
            "--cas-dir".to_string(),
            "/var/lib/spawn/cas-flag".to_string(),
        ];
        let config = Config::from_env(env(&pairs), &args).unwrap();
        assert_eq!(config.cells, ["c0", "c1"]);
        assert_eq!(config.public_prefix, "/gw");
        assert_eq!(
            config.cas_dir.as_deref(),
            Some(Path::new("/var/lib/spawn/cas-flag"))
        );
        assert_eq!(config.listen.port(), 9);
        assert_eq!(config.workers, 12);
        assert_eq!(config.db_pool, 9);

        let flag_eq_args = ["--cas-dir=/var/lib/spawn/cas-eq".to_string()];
        let eq_cfg = Config::from_env(env(&pairs), &flag_eq_args).unwrap();
        assert_eq!(
            eq_cfg.cas_dir.as_deref(),
            Some(Path::new("/var/lib/spawn/cas-eq"))
        );
        let env_only_cfg = Config::from_env(env(&pairs), &[]).unwrap();
        assert_eq!(
            env_only_cfg.cas_dir.as_deref(),
            Some(Path::new("/var/lib/spawn/cas-env"))
        );
        assert_eq!(
            config.passfile.as_deref(),
            Some(Path::new("/run/secrets/pgpass"))
        );

        let mut home_pairs = BASE.to_vec();
        home_pairs.push(("HOME", "/home/gw"));
        let home_cfg = Config::from_env(env(&home_pairs), &[]).unwrap();
        assert_eq!(
            home_cfg.passfile.as_deref(),
            Some(Path::new("/home/gw/.pgpass"))
        );
    }

    #[test]
    fn missing_and_bad_values_are_refused() {
        assert!(Config::from_env(env(&BASE[1..]), &[]).is_err());
        for bad in ["gw", "/a/../b", "/a//b", "/a%2f"] {
            assert!(normalize_prefix(bad).is_err(), "{bad}");
        }
        // Taken as any prefix: the gateway strips it before it refuses the
        // admin bridge's routes.
        for (internal, kept) in [
            ("/internal", "/internal"),
            ("/internal/", "/internal"),
            ("/internal/v1", "/internal/v1"),
            ("/internal/gw", "/internal/gw"),
        ] {
            assert_eq!(normalize_prefix(internal).unwrap(), kept, "{internal}");
        }
        assert_eq!(normalize_prefix("/internals").unwrap(), "/internals");
        assert_eq!(normalize_prefix("/gw/internal").unwrap(), "/gw/internal");
        let mut pairs = BASE.to_vec();
        pairs.push((ENV_CELLS, "c0,"));
        assert!(Config::from_env(env(&pairs), &[]).is_err());
        assert!(Config::from_env(env(&BASE), &["--listen".into()]).is_err());

        for bad_workers in [
            "",
            "   ",
            "0",
            "-1",
            "abc",
            "1.5",
            "999999999999999999999999",
        ] {
            let mut pairs = BASE.to_vec();
            pairs.push((ENV_WORKERS, bad_workers));
            let err = Config::from_env(env(&pairs), &[]).expect_err("bad workers");
            assert!(err.contains(ENV_WORKERS), "{bad_workers:?}: {err}");
        }
        for bad_pool in ["", "0", "-2", "abc", "1.0", "999999999999999999999999"] {
            let mut pairs = BASE.to_vec();
            pairs.push((ENV_DB_POOL, bad_pool));
            let err = Config::from_env(env(&pairs), &[]).expect_err("bad db pool");
            assert!(err.contains(ENV_DB_POOL), "{bad_pool:?}: {err}");
        }

        // The DB pool size is plumbing a restart changes, like workers.
        let base = Config::from_env(env(&BASE), &[]).unwrap();
        let mut moved = BASE.to_vec();
        moved.push((ENV_DB_POOL, "12"));
        let next = Config::from_env(env(&moved), &[]).unwrap();
        assert_eq!(base.immutable_changes(&next), [ENV_DB_POOL]);
        let mut moved_workers = BASE.to_vec();
        moved_workers.push((ENV_WORKERS, "32"));
        let next_workers = Config::from_env(env(&moved_workers), &[]).unwrap();
        assert_eq!(base.immutable_changes(&next_workers), [ENV_WORKERS]);
    }

    #[test]
    fn the_admin_bridge_is_loopback_only_and_configured_whole() {
        let config = Config::from_env(env(&BASE), &[]).unwrap();
        assert_eq!(config.admin, None, "off unless configured");

        let mut pairs = BASE.to_vec();
        pairs.push((ENV_ADMIN_LISTEN, "127.0.0.1:18097"));
        pairs.push((ENV_ADMIN_TOKEN_FILE, "/run/credentials/admin.token"));
        let config = Config::from_env(env(&pairs), &[]).unwrap();
        assert_eq!(
            config.admin,
            Some(AdminConfig {
                listen: "127.0.0.1:18097".parse().unwrap(),
                token_file: PathBuf::from("/run/credentials/admin.token"),
            })
        );
        let mut v6 = BASE.to_vec();
        v6.push((ENV_ADMIN_LISTEN, "[::1]:18097"));
        v6.push((ENV_ADMIN_TOKEN_FILE, "/t"));
        assert!(Config::from_env(env(&v6), &[]).unwrap().admin.is_some());

        for public in [
            "0.0.0.0:18097",
            "[::]:18097",
            "10.0.0.5:18097",
            "35.215.71.93:1",
        ] {
            let mut pairs = BASE.to_vec();
            pairs.push((ENV_ADMIN_LISTEN, public));
            pairs.push((ENV_ADMIN_TOKEN_FILE, "/t"));
            let error = Config::from_env(env(&pairs), &[]).expect_err(public);
            assert!(error.contains("loopback"), "{public}: {error}");
        }
        for (name, value) in [
            (ENV_ADMIN_LISTEN, "127.0.0.1:18097"),
            (ENV_ADMIN_TOKEN_FILE, "/t"),
        ] {
            let mut pairs = BASE.to_vec();
            pairs.push((name, value));
            let error = Config::from_env(env(&pairs), &[]).expect_err(name);
            assert!(error.contains("go together"), "{name}: {error}");
        }
        let mut relative = BASE.to_vec();
        relative.push((ENV_ADMIN_LISTEN, "127.0.0.1:1"));
        relative.push((ENV_ADMIN_TOKEN_FILE, "token"));
        assert!(Config::from_env(env(&relative), &[]).is_err());
        let mut garbage = BASE.to_vec();
        garbage.push((ENV_ADMIN_LISTEN, "localhost"));
        garbage.push((ENV_ADMIN_TOKEN_FILE, "/t"));
        assert!(Config::from_env(env(&garbage), &[]).is_err());

        // Only a restart changes the bridge.
        let mut moved = pairs.clone();
        moved[4] = (ENV_ADMIN_LISTEN, "127.0.0.1:18098");
        let next = Config::from_env(env(&moved), &[]).unwrap();
        assert_eq!(config.immutable_changes(&next), [ENV_ADMIN_LISTEN]);
    }

    #[test]
    fn load_credential_database_url_and_fail_closed_checks() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("spawn-gw-cred-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        let cred_dir = dir.to_string_lossy().to_string();

        // When CREDENTIALS_DIRECTORY has no credential file, fall back gracefully to env.
        let mut pairs = BASE.to_vec();
        pairs.push((ENV_CREDENTIALS_DIRECTORY, &cred_dir));
        let cfg = Config::from_env_with_credentials(env(&pairs), &[]).expect("fallback");
        assert_eq!(cfg.database_url, "postgres://gw:pw@localhost/spawn");

        // When credential file exists (0400), it takes precedence over ENV_DATABASE_URL.
        let keep_pw = "keep_secret_pass_4921";
        let keep_url = format!("postgres://gw:{keep_pw}@127.0.0.1/keep_db");
        let cred_path = dir.join(CREDENTIAL_DATABASE_URL);
        fs::write(&cred_path, format!("{keep_url}\n")).expect("write");
        fs::set_permissions(&cred_path, fs::Permissions::from_mode(0o400)).expect("chmod 400");
        let cfg = Config::from_env_with_credentials(env(&pairs), &[]).expect("keep url");
        assert_eq!(cfg.database_url, keep_url);
        assert!(!format!("{cfg:?}").contains(keep_pw));

        // Fail-closed cases exit 78 (never falling back to ENV_DATABASE_URL and never leaking value).
        fs::set_permissions(&cred_path, fs::Permissions::from_mode(0o644)).expect("chmod 644");
        let err_mode = Config::from_env_with_credentials(env(&pairs), &[]).unwrap_err();
        assert_eq!(err_mode.exit_code, CREDENTIAL_EXIT_CODE);
        assert!(err_mode.message.contains(CREDENTIAL_DATABASE_URL));
        assert!(!err_mode.message.contains(keep_pw));

        fs::set_permissions(&cred_path, fs::Permissions::from_mode(0o600)).expect("chmod 600");
        fs::write(&cred_path, "\n").expect("write empty newline");
        let err_empty = Config::from_env_with_credentials(env(&pairs), &[]).unwrap_err();
        assert_eq!(err_empty.exit_code, CREDENTIAL_EXIT_CODE);

        fs::write(&cred_path, "postgres://a\npostgres://b\n").expect("write multi");
        let err_multi = Config::from_env_with_credentials(env(&pairs), &[]).unwrap_err();
        assert_eq!(err_multi.exit_code, CREDENTIAL_EXIT_CODE);

        fs::remove_file(&cred_path).expect("rm");
        let target = dir.join("sym-target");
        fs::write(&target, &keep_url).expect("target");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).expect("chmod");
        std::os::unix::fs::symlink(&target, &cred_path).expect("symlink");
        let err_sym = Config::from_env_with_credentials(env(&pairs), &[]).unwrap_err();
        assert_eq!(err_sym.exit_code, CREDENTIAL_EXIT_CODE);
        assert!(!err_sym.message.contains(keep_pw));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn s3_offload_config_is_opt_in_and_immutable_on_reload() {
        use crate::s3_offload::{
            ENV_S3_BUCKET, ENV_S3_CREDENTIALS_FILE, ENV_S3_ENDPOINT, ENV_S3_MIN_BYTES,
        };
        let off = Config::from_env(env(&BASE), &[]).unwrap();
        assert_eq!(off.s3_offload, None);

        let mut on_pairs = BASE.to_vec();
        on_pairs.extend([
            (ENV_S3_ENDPOINT, "https://acct.r2.cloudflarestorage.com"),
            (ENV_S3_BUCKET, "spawn-art"),
            (
                ENV_S3_CREDENTIALS_FILE,
                "/run/keep/artifacts-s3.credentials",
            ),
        ]);
        let on = Config::from_env(env(&on_pairs), &[]).unwrap();
        assert!(on.s3_offload.is_some());
        assert!(!off.immutable_changes(&on).is_empty());

        on_pairs.push((ENV_S3_MIN_BYTES, "524288"));
        let next = Config::from_env(env(&on_pairs), &[]).unwrap();
        assert_eq!(on.immutable_changes(&next), [ENV_S3_MIN_BYTES]);
    }
}
