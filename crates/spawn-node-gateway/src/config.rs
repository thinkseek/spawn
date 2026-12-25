//! Gateway environment and CLI configuration parsing, reload immutability
//! checks, and strict secret-file loading.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;
use zeroize::Zeroizing;

use crate::dbpool::{DEFAULT_DB_ACQUIRE_MS, DEFAULT_DB_POOL};
use crate::limits::{API_PER_WINDOW, ARTIFACT_PER_WINDOW, Rates};
use crate::s3_offload::S3OffloadConfig;

/// Systemd `LoadCredential=` runtime directory variable.
pub const ENV_CREDENTIALS_DIRECTORY: &str = "CREDENTIALS_DIRECTORY";
/// Keep credential ID for the restricted `spawn_node_gateway` PostgreSQL URL.
pub const CREDENTIAL_DATABASE_URL: &str = "spawn-node-gateway.database-url";
/// Exit status (`EX_CONFIG`) on Keep credential faults.
pub const CREDENTIAL_EXIT_CODE: u8 = 78;

/// Configuration error carrying a process exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// Human-readable error diagnostic (never contains secret bytes).
    pub message: String,
    /// Process exit status (`78` on credential faults, `1` otherwise).
    pub exit_code: u8,
}

/// Restricted `spawn_node_gateway` PostgreSQL URL variable.
pub const ENV_DATABASE_URL: &str = "SPAWN_NODE_GATEWAY_DATABASE_URL";
/// Primary PKCS#8 Ed25519 key file path variable.
pub const ENV_KEY_FILE: &str = "SPAWN_NODE_GATEWAY_KEY_FILE";
/// Public HTTP listen socket address variable.
pub const ENV_LISTEN: &str = "SPAWN_NODE_GATEWAY_LISTEN";
/// Artifact storage root directory variable.
pub const ENV_ARTIFACTS: &str = "SPAWN_NODE_ARTIFACTS";
/// Job result spool directory variable.
pub const ENV_RESULTS: &str = "SPAWN_NODE_RESULTS";
/// Optional D6 CAS root directory variable.
pub const ENV_CAS_DIR: &str = "SPAWN_NODE_GATEWAY_CAS_DIR";
/// Comma-separated cell IDs variable.
pub const ENV_CELLS: &str = "SPAWN_NODE_GATEWAY_CELLS";
/// Optional reverse-proxy URL path prefix variable.
pub const ENV_PUBLIC_PREFIX: &str = "SPAWN_NODE_GATEWAY_PUBLIC_PREFIX";
/// HTTP worker thread count variable.
pub const ENV_WORKERS: &str = "SPAWN_NODE_GATEWAY_WORKERS";
/// Shared PostgreSQL pool size variable.
pub const ENV_DB_POOL: &str = "SPAWN_NODE_GATEWAY_DB_POOL";
/// Per-attempt PostgreSQL pool acquire timeout in milliseconds variable.
///
/// When all [`DEFAULT_DB_POOL`] connections are checked out, an acquire waits
/// this long before returning the `busy` refusal. Bumping it (or the pool
/// size) gives heartbeats a fair chance during backup-dump slowdowns.
pub const ENV_DB_ACQUIRE_MS: &str = "SPAWN_NODE_GATEWAY_DB_ACQUIRE_MS";
/// API requests-per-window variable (SIGHUP reloadable).
pub const ENV_API_PER_WINDOW: &str = "SPAWN_NODE_GATEWAY_API_PER_WINDOW";
/// Artifact requests-per-window variable (SIGHUP reloadable).
pub const ENV_ARTIFACT_PER_WINDOW: &str = "SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW";
/// SIGHUP environment file variable.
pub const ENV_RELOAD_FILE: &str = "SPAWN_RELOAD_FILE";
/// Systemd `sd_notify(3)` socket variable.
pub const ENV_NOTIFY_SOCKET: &str = "NOTIFY_SOCKET";
/// Loopback admin bridge listen address variable.
pub const ENV_ADMIN_LISTEN: &str = "SPAWN_NODE_GATEWAY_ADMIN_LISTEN";
/// Loopback admin bridge bearer token file variable.
pub const ENV_ADMIN_TOKEN_FILE: &str = "SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE";
/// Optional non-secret `SRW1` X25519 recipient public key (`srw1pub_...`) advertised in
/// heartbeat acks and enforced on `POST /node/v1/raw-sessions/segments`.
pub const ENV_RAW_ARCHIVE_PUBKEY: &str = "SPAWN_NODE_RAW_ARCHIVE_PUBKEY";
/// Optional local immutable directory for `SRW1` raw session segments when S3 is unset.
pub const ENV_RAW_SESSIONS_DIR: &str = "SPAWN_NODE_RAW_SESSIONS_DIR";
/// Upper bound on per-window rate allowances.
pub const MAX_PER_WINDOW: u32 = 100_000;
/// Default listen socket address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18096";
/// Default cell ID.
pub const DEFAULT_CELL: &str = "c0";
/// Default HTTP worker thread count.
pub const DEFAULT_WORKERS: usize = 64;

/// Loopback admin bridge configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminConfig {
    /// Loopback socket address (never non-loopback).
    pub listen: SocketAddr,
    /// Absolute path to the bearer token file.
    pub token_file: PathBuf,
}

/// Complete gateway startup configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// PostgreSQL connection URL (hidden in `Debug`).
    pub database_url: String,
    /// Primary PKCS#8 Ed25519 key file path.
    pub key_file: PathBuf,
    /// Public HTTP listen socket address.
    pub listen: SocketAddr,
    /// Artifact storage root directory.
    pub artifacts: PathBuf,
    /// Job result spool directory.
    pub results: PathBuf,
    /// Optional D6 CAS root directory.
    pub cas_dir: Option<PathBuf>,
    /// Cell IDs served by this gateway.
    pub cells: Vec<String>,
    /// Normalized URL prefix (`""` or `"/seg/..."`).
    pub public_prefix: String,
    /// Synchronous HTTP worker thread count.
    pub workers: usize,
    /// Shared PostgreSQL connection pool size.
    pub db_pool: usize,
    /// Per-attempt pool acquire timeout in milliseconds (positive).
    pub db_acquire_ms: u64,
    /// Optional libpq passfile path.
    pub passfile: Option<PathBuf>,
    /// Rate-limit allowances (SIGHUP reloadable).
    pub rates: Rates,
    /// Optional SIGHUP reload file path.
    pub reload_file: Option<PathBuf>,
    /// Optional systemd notification socket.
    pub notify_socket: Option<String>,
    /// Optional loopback admin bridge configuration.
    pub admin: Option<AdminConfig>,
    /// Optional S3/R2/COS offload configuration.
    pub s3_offload: Option<S3OffloadConfig>,
    /// Optional non-secret `SRW1` X25519 recipient public key (`srw1pub_...`).
    pub raw_archive_pubkey: Option<String>,
    /// Optional local immutable directory for `SRW1` raw session segments.
    pub raw_sessions_dir: Option<PathBuf>,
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
            .field("db_acquire_ms", &self.db_acquire_ms)
            .field("passfile", &self.passfile)
            .field("rates", &self.rates)
            .field("reload_file", &self.reload_file)
            .field("notify_socket", &self.notify_socket)
            .field("admin", &self.admin)
            .field("s3_offload", &self.s3_offload)
            .field("raw_archive_pubkey", &self.raw_archive_pubkey)
            .field("raw_sessions_dir", &self.raw_sessions_dir)
            .finish()
    }
}

impl Config {
    /// Parses gateway configuration from `env` and CLI `args`.
    pub fn from_env(env: impl Fn(&str) -> Option<String>, args: &[String]) -> Result<Self, String> {
        Self::parse_with_db_override(&env, None, args)
    }

    /// Parses configuration, preferring a Keep `$CREDENTIALS_DIRECTORY` database URL file.
    pub fn from_env_with_credentials(
        env: impl Fn(&str) -> Option<String>,
        args: &[String],
    ) -> Result<Self, ConfigError> {
        let db_override = match env(ENV_CREDENTIALS_DIRECTORY).filter(|d| !d.trim().is_empty()) {
            Some(dir) => read_credential_value(Path::new(&dir), CREDENTIAL_DATABASE_URL).map_err(
                |message| ConfigError {
                    message,
                    exit_code: CREDENTIAL_EXIT_CODE,
                },
            )?,
            None => None,
        };
        Self::parse_with_db_override(&env, db_override, args).map_err(|message| ConfigError {
            message,
            exit_code: 1,
        })
    }

    fn parse_with_db_override(
        env: &dyn Fn(&str) -> Option<String>,
        db_override: Option<String>,
        args: &[String],
    ) -> Result<Self, String> {
        let non_empty = |name: &str| env(name).filter(|v| !v.is_empty());
        let required = |name: &str| non_empty(name).ok_or_else(|| format!("{name} is not set"));
        let database_url = match db_override {
            Some(url) => url,
            None => required(ENV_DATABASE_URL)?,
        };
        let (public_prefix, cas_dir) = parse_cli_args(
            env(ENV_PUBLIC_PREFIX).unwrap_or_default(),
            non_empty(ENV_CAS_DIR).map(PathBuf::from),
            args,
        )?;
        let listen = non_empty(ENV_LISTEN)
            .unwrap_or_else(|| DEFAULT_LISTEN.to_string())
            .parse()
            .map_err(|_| format!("{ENV_LISTEN} is not host:port"))?;
        let cells: Vec<String> = non_empty(ENV_CELLS)
            .unwrap_or_else(|| DEFAULT_CELL.to_string())
            .split(',')
            .map(|cell| cell.trim().to_string())
            .collect();
        if cells.iter().any(|cell| !is_cell_id(cell)) {
            return Err(format!(
                "{ENV_CELLS}: a cell id is 1 to 64 of a-z A-Z 0-9 . _ -"
            ));
        }
        let workers = parse_positive_usize(env, ENV_WORKERS, DEFAULT_WORKERS)?;
        let db_pool = parse_positive_usize(env, ENV_DB_POOL, DEFAULT_DB_POOL)?;
        let db_acquire_ms = parse_positive_u64(env, ENV_DB_ACQUIRE_MS, DEFAULT_DB_ACQUIRE_MS)?;
        let rates = Rates {
            api: per_window(env, ENV_API_PER_WINDOW, API_PER_WINDOW)?,
            artifact: per_window(env, ENV_ARTIFACT_PER_WINDOW, ARTIFACT_PER_WINDOW)?,
        };
        let (pgpassfile, home) = (env("PGPASSFILE"), env("HOME"));
        let passfile = spawn_postgres::resolve_passfile_path(
            pgpassfile.as_deref().map(OsStr::new),
            home.as_deref().map(OsStr::new),
        );
        let admin = admin_config(env)?;
        let s3_offload = S3OffloadConfig::from_env(env)?;
        let raw_archive_pubkey = non_empty(ENV_RAW_ARCHIVE_PUBKEY)
            .map(|v| {
                let t = v.trim().to_string();
                spawn_node_proto::raw_archive::ArchivePublicKey::parse(&t)
                    .map_err(|e| format!("{ENV_RAW_ARCHIVE_PUBKEY}: {e}"))?;
                Ok::<String, String>(t)
            })
            .transpose()?;
        let raw_sessions_dir = non_empty(ENV_RAW_SESSIONS_DIR).map(PathBuf::from);
        let artifacts = PathBuf::from(required(ENV_ARTIFACTS)?);
        if admin.is_some() && !crate::admin::plain_dir(&artifacts) {
            return Err(format!(
                "{ENV_ARTIFACTS} must name its directory itself with the admin bridge on: no `.` or `..` component, no trailing /"
            ));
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
            db_acquire_ms,
            passfile,
            rates,
            reload_file: non_empty(ENV_RELOAD_FILE).map(PathBuf::from),
            notify_socket: non_empty(ENV_NOTIFY_SOCKET),
            admin,
            s3_offload,
            raw_archive_pubkey,
            raw_sessions_dir,
        })
    }

    /// Names of restart-only settings differing between `self` and `next`.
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
            (ENV_DB_ACQUIRE_MS, self.db_acquire_ms != next.db_acquire_ms),
            ("PGPASSFILE", self.passfile != next.passfile),
            (
                ENV_ADMIN_LISTEN,
                self.admin.as_ref().map(|a| a.listen) != next.admin.as_ref().map(|a| a.listen),
            ),
            (
                ENV_ADMIN_TOKEN_FILE,
                self.admin.as_ref().map(|a| &a.token_file)
                    != next.admin.as_ref().map(|a| &a.token_file),
            ),
            (
                ENV_RAW_ARCHIVE_PUBKEY,
                self.raw_archive_pubkey != next.raw_archive_pubkey,
            ),
            (
                ENV_RAW_SESSIONS_DIR,
                self.raw_sessions_dir != next.raw_sessions_dir,
            ),
        ]
        .into_iter()
        .filter_map(|(name, diff)| diff.then_some(name))
        .collect();
        changed.extend(S3OffloadConfig::changed_env_keys(
            self.s3_offload.as_ref(),
            next.s3_offload.as_ref(),
        ));
        changed
    }
}

fn parse_cli_args(
    mut public_prefix: String,
    mut cas_dir: Option<PathBuf>,
    args: &[String],
) -> Result<(String, Option<PathBuf>), String> {
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (flag, val) = match arg.split_once('=') {
            Some((k, v)) if matches!(k, "--public-prefix" | "--cas-dir") => (k, v),
            _ if matches!(arg.as_str(), "--public-prefix" | "--cas-dir") => (
                arg.as_str(),
                rest.next()
                    .ok_or_else(|| format!("{arg} needs a value"))?
                    .as_str(),
            ),
            _ => {
                return Err(format!(
                    "unknown argument {arg:?} (only --public-prefix, --cas-dir)"
                ));
            }
        };
        if flag == "--public-prefix" {
            public_prefix = val.to_string();
        } else {
            cas_dir = (!val.is_empty()).then(|| PathBuf::from(val));
        }
    }
    Ok((public_prefix, cas_dir))
}

fn parse_positive_usize(
    env: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: usize,
) -> Result<usize, String> {
    match env(name) {
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|v| *v >= 1)
            .ok_or_else(|| format!("{name} must be an integer >= 1")),
    }
}

fn parse_positive_u64(
    env: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: u64,
) -> Result<u64, String> {
    match env(name) {
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|v| *v >= 1)
            .ok_or_else(|| format!("{name} must be a whole number of milliseconds >= 1")),
    }
}

fn admin_config(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<AdminConfig>, String> {
    let set = |name: &str| env(name).filter(|v| !v.trim().is_empty());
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
                    "{ENV_ADMIN_LISTEN} must be a loopback address (127.0.0.0/8 or [::1]), not {}: the admin bridge is never exposed",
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

fn per_window(
    env: &dyn Fn(&str) -> Option<String>,
    name: &str,
    default: u32,
) -> Result<u32, String> {
    let Some(raw) = env(name).filter(|v| !v.trim().is_empty()) else {
        return Ok(default);
    };
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|v| (1..=MAX_PER_WINDOW).contains(v))
        .ok_or_else(|| format!("{name} must be a whole number from 1 to {MAX_PER_WINDOW}"))
}

/// Reads a mode-`0400`/`0600`, non-symlink, regular UTF-8 secret file bounded by `max_bytes`.
pub(crate) fn read_strict_secret_file(
    path: &Path,
    desc: &str,
    max_bytes: u64,
    reject_empty: bool,
) -> Result<Zeroizing<String>, String> {
    let flags = (OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC)
        .bits()
        .cast_signed();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| format!("{desc}: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("{desc}: {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{desc} must be a regular file"));
    }
    let mode = meta.permissions().mode() & 0o7777;
    if mode != 0o400 && mode != 0o600 {
        return Err(format!("{desc} has mode {mode:o}: must be 0400 or 0600"));
    }
    if reject_empty && meta.len() == 0 {
        return Err(format!("{desc} is empty"));
    }
    if meta.len() > max_bytes {
        return Err(format!("{desc} exceeds {max_bytes} bytes"));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{desc}: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{desc} exceeds {max_bytes} bytes"));
    }
    let raw = std::mem::take(&mut *bytes);
    String::from_utf8(raw)
        .map(Zeroizing::new)
        .map_err(|_| format!("{desc} is not valid UTF-8"))
}

fn read_credential_value(cred_dir: &Path, id: &str) -> Result<Option<String>, String> {
    let path = cred_dir.join(id);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("credential {id}: {err}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("credential {id} must be a regular file"));
    }
    if meta.len() == 0 {
        return Err(format!("credential {id} is empty"));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "credential {id} has mode {mode:o}: must be 0400 or 0600"
        ));
    }
    let raw = String::from_utf8(fs::read(&path).map_err(|e| format!("credential {id}: {e}"))?)
        .map_err(|_| format!("credential {id} is not valid UTF-8"))?;
    let trimmed = raw
        .strip_suffix('\n')
        .map_or(raw.as_str(), |r| r.strip_suffix('\r').unwrap_or(r));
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

/// Validates and normalizes `prefix` (`""` or `"/seg/seg"`, no trailing `/` or `.`/`..`).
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
            .all(|s| !s.is_empty() && s != "." && s != "..");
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
    use std::collections::BTreeMap;

    fn env_with(extra: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let mut map = BTreeMap::from([
            (
                ENV_DATABASE_URL.to_string(),
                "postgres://u:p@127.0.0.1:5432/x".to_string(),
            ),
            (ENV_KEY_FILE.to_string(), "/tmp/key".to_string()),
            (ENV_ARTIFACTS.to_string(), "/tmp/artifacts".to_string()),
            (ENV_RESULTS.to_string(), "/tmp/results".to_string()),
        ]);
        for (name, value) in extra {
            map.insert((*name).to_string(), (*value).to_string());
        }
        move |name: &str| map.get(name).cloned()
    }

    fn parse(extra: &[(&str, &str)]) -> Result<Config, String> {
        Config::parse_with_db_override(&env_with(extra), None, &[])
    }

    #[test]
    fn db_acquire_ms_defaults_to_historical_5000() {
        let config = parse(&[]).unwrap();
        assert_eq!(config.db_acquire_ms, DEFAULT_DB_ACQUIRE_MS);
        assert_eq!(config.db_acquire_ms, 5_000);
        assert_eq!(config.db_pool, DEFAULT_DB_POOL);
    }

    #[test]
    fn default_constants_are_pinned_to_documented_values() {
        assert_eq!(DEFAULT_WORKERS, 64);
        assert_eq!(DEFAULT_DB_POOL, 6);
        assert_eq!(DEFAULT_DB_ACQUIRE_MS, 5_000);
    }

    #[test]
    fn db_acquire_ms_parses_trimmed_positive_value() {
        let config = parse(&[(ENV_DB_ACQUIRE_MS, "  1234 ")]).unwrap();
        assert_eq!(config.db_acquire_ms, 1_234);
    }

    #[test]
    fn db_acquire_ms_rejects_values_that_are_not_positive_whole_ms() {
        for bad in ["0", "-1", "abc", "1.5", "100ms", ""] {
            let error = parse(&[(ENV_DB_ACQUIRE_MS, bad)])
                .err()
                .unwrap_or_else(|| panic!("{bad:?} must be rejected"));
            assert!(
                error.contains(ENV_DB_ACQUIRE_MS),
                "error {error:?} should name {ENV_DB_ACQUIRE_MS}"
            );
        }
    }

    #[test]
    fn db_pool_still_requires_positive() {
        assert!(parse(&[(ENV_DB_POOL, "0")]).is_err());
        assert_eq!(parse(&[(ENV_DB_POOL, "3")]).unwrap().db_pool, 3);
    }

    #[test]
    fn db_acquire_ms_change_is_restart_only() {
        let base = parse(&[]).unwrap();
        let mut next = base.clone();
        next.db_acquire_ms = 9_000;
        let changed = base.immutable_changes(&next);
        assert!(
            changed.contains(&ENV_DB_ACQUIRE_MS),
            "expected {ENV_DB_ACQUIRE_MS} in immutable changes, got {changed:?}"
        );
    }
}
