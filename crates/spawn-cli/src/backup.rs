//! `spawn backup`: hourly PG dumps, daily full/incremental source+transcript+sync bundles,
//! restore verification, restore drills (`restore_drill`), and recoverable CAS (`recoverable`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use spawn_node_proto::codec::hex;
use spawn_node_proto::sigv4::{SigV4, canonical_query_string, uri_encode};
use spawn_postgres::PostgresStore;

use crate::Flags;
use crate::config::{
    CREDENTIAL_EXIT_CODE, curl_config_quoted, curl_proto_for, database_url_secret, env_or,
    env_value, open_store, workspace_root,
};

mod recoverable;
mod restore_drill;
mod store;
mod sync_dir;

const DEFAULT_LIMIT_MB: u64 = 10_000;
const DEFAULT_ALERT_MB: u64 = 8_000;
const MB: u64 = 1_000_000;
const CRED_R2: &str = "r2.credentials";
const CRED_BACKUP_KEY: &str = "backup.encryption-key";
const CRED_DRILL_DB_URL: &str = "spawn.backup-drill-database-url";
const BUNDLE_SCRATCH: &str = ".spawn-backup-bundle";
const GET_ATTEMPTS: u32 = 6;
const GET_STALL_BYTES: u64 = 4096;
const GET_STALL_SECS: u64 = 60;
const GET_FLOOR_BYTES_PER_SEC: u64 = 64 * 1024;

pub(crate) const USAGE: &str = "usage: spawn backup dump|bundle|verify [--root <dir>]\n       spawn backup restore-drill [--root <dir>] [--into <dir>] [--keep] [--only missions|controllers|transcripts|sync]\n       spawn backup cas snapshot|restore|verify|key-of [...]";
pub(crate) const KEY_NAME_RULE: &str = "is not a backup key name (k and a number from 1, as k2)";
pub(crate) const CAS_USAGE: &str = recoverable::CAS_USAGE;
pub(crate) const STORE_USAGE: &str = store::USAGE;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PgUrl {
    pub(crate) user: String,
    pub(crate) password: String,
    pub(crate) host: String,
    pub(crate) port: String,
    pub(crate) database: String,
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) = text
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            && b != 0
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_pg_url(url: &str) -> Result<PgUrl, String> {
    let (scheme, rest) = url
        .split_once("://")
        .filter(|(s, _)| *s == "postgres" || *s == "postgresql")
        .ok_or_else(|| "not a postgres:// URL".to_string())?;
    let _ = scheme;
    let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.contains(',') {
        return Err("a URL of several hosts is not read".to_string());
    }
    let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
    let (host, port) = if let Some(r) = hostport.strip_prefix('[') {
        let (h, r) = r
            .split_once(']')
            .ok_or_else(|| "an unterminated IPv6 host".to_string())?;
        (h, r.strip_prefix(':').unwrap_or(""))
    } else {
        hostport.split_once(':').unwrap_or((hostport, ""))
    };
    let mut parsed = PgUrl {
        user: percent_decode(user),
        password: percent_decode(password),
        host: percent_decode(host),
        port: port.to_string(),
        database: percent_decode(database),
    };
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let val = percent_decode(value);
        match name {
            "host" => parsed.host = val,
            "port" => parsed.port = val,
            "user" => parsed.user = val,
            "password" => parsed.password = val,
            "dbname" => parsed.database = val,
            _ => {}
        }
    }
    if parsed.port.is_empty() {
        parsed.port = "5432".to_string();
    }
    Ok(parsed)
}

impl PgUrl {
    fn server(&self) -> String {
        if self.host.is_empty() {
            "localhost".to_string()
        } else if self.host.starts_with('/') {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = vec![
            ("PGCONNECT_TIMEOUT", "20".to_string()),
            ("PGPORT", self.port.clone()),
        ];
        for (k, v) in [
            ("PGHOST", &self.host),
            ("PGUSER", &self.user),
            ("PGPASSWORD", &self.password),
        ] {
            if !v.is_empty() {
                env.push((k, v.clone()));
            }
        }
        env
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) root: PathBuf,
    pub(crate) key_file: PathBuf,
    pub(crate) seal: Result<Key, String>,
    pub(crate) r2: R2,
    pub(crate) pg_bin: Option<PathBuf>,
    pub(crate) compress: String,
    pub(crate) transcript_days: i64,
    pub(crate) limit_bytes: u64,
    pub(crate) alert_bytes: u64,
    pub(crate) prefix: String,
    pub(crate) drill_url: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct R2 {
    pub(crate) endpoint: String,
    pub(crate) bucket: String,
    pub(crate) access_key: String,
    pub(crate) secret_key: String,
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.mode() & 0o777
}

fn path_err(path: &Path, err: impl std::fmt::Display) -> String {
    format!("{}: {err}", path.display())
}

fn ensure_ok(cond: bool, msg: impl FnOnce() -> String) -> Result<(), String> {
    if cond { Ok(()) } else { Err(msg()) }
}

fn private_file(path: &Path, what: &str) -> Result<File, String> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| format!("{what} {}: {e}", path.display()))?;
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = File::open(path).map_err(|e| format!("{what} {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("{what} {}: {e}", path.display()))?;
    ensure_ok(meta.is_file(), || {
        format!("{what} {} is not a file", path.display())
    })?;
    ensure_ok(meta.len() > 0, || {
        format!("{what} {} is empty", path.display())
    })?;
    ensure_ok(
        meta.len() <= crate::config::MAX_CREDENTIAL_BYTES as u64,
        || {
            format!(
                "{what} {} exceeds {} bytes",
                path.display(),
                crate::config::MAX_CREDENTIAL_BYTES
            )
        },
    )?;
    #[cfg(unix)]
    {
        let mode = mode_of(&meta);
        ensure_ok(matches!(mode, 0o400 | 0o600), || {
            format!(
                "{what} {} has mode {mode:o}: it must be 600 (or 400)",
                path.display()
            )
        })?;
    }
    Ok(file)
}

pub(crate) fn key_name(named: Option<&str>) -> Result<String, String> {
    let Some(name) = named else {
        return Ok("k1".to_string());
    };
    let mut digits = name.strip_prefix('k').unwrap_or("").bytes();
    if digits.next().is_some_and(|b| (b'1'..=b'9').contains(&b))
        && digits.all(|b| b.is_ascii_digit())
    {
        Ok(name.to_string())
    } else {
        Err(KEY_NAME_RULE.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) name: String,
    pub(crate) file: PathBuf,
}

fn key_dir() -> PathBuf {
    env_value("SPAWN_BACKUP_KEY_DIR").map_or_else(|| home().join(".config/spawn"), PathBuf::from)
}

fn find_key(name: &str, explicit: Option<PathBuf>, dir: &Path) -> Result<Key, String> {
    let mk = |file: PathBuf| Key {
        name: name.to_string(),
        file,
    };
    let named = dir.join(format!("backup.key.{name}"));
    if name != "k1" {
        return if named.exists() {
            Ok(mk(named))
        } else {
            Err(named.display().to_string())
        };
    }
    if let Some(file) = explicit {
        return if file.exists() {
            Ok(mk(file))
        } else {
            Err(file.display().to_string())
        };
    }
    let old = dir.join("backup.key");
    if named.exists() {
        Ok(mk(named))
    } else if old.exists() {
        Ok(mk(old))
    } else {
        Err(format!("{} (or backup.key)", named.display()))
    }
}

pub(super) fn is_credential_error(reason: &str) -> bool {
    reason.starts_with("credential ")
}

pub(super) fn config_exit_code(reason: &str) -> i32 {
    if is_credential_error(reason) {
        CREDENTIAL_EXIT_CODE
    } else {
        2
    }
}

fn drill_database_url() -> Result<Option<String>, String> {
    if let Some(url) = crate::config::credential_secret(CRED_DRILL_DB_URL)? {
        return Ok(Some(url.into_inner()));
    }
    Ok(env_value("SPAWN_BACKUP_DRILL_DATABASE_URL"))
}

fn find_key_with_credentials(
    name: &str,
    cred_dir: Option<&Path>,
    explicit: Option<PathBuf>,
    dir: &Path,
) -> Result<Key, String> {
    if let Some(cdir) = cred_dir {
        let named = format!("backup.key.{name}");
        for candidate in [
            Some(named.as_str()),
            (name == "k1").then_some(CRED_BACKUP_KEY),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(file) = crate::config::load_credential_file(Some(cdir), candidate)? {
                return Ok(Key {
                    name: name.to_string(),
                    file,
                });
            }
        }
    }
    find_key(name, explicit, dir)
}

fn key_on_host(name: &str) -> Result<Key, String> {
    find_key_with_credentials(
        name,
        env_value("CREDENTIALS_DIRECTORY").as_deref().map(Path::new),
        env_value("SPAWN_BACKUP_KEY_FILE").map(PathBuf::from),
        &key_dir(),
    )
}

fn host_private_key(name: &str, missing_prefix: &str) -> Result<Key, String> {
    let key = key_on_host(name).map_err(|err| {
        if is_credential_error(&err) {
            err
        } else {
            format!("{missing_prefix} its key file {err} is not on this host")
        }
    })?;
    drop(private_file(&key.file, "the backup key")?);
    Ok(key)
}

fn reading_key(name: &str, what: &str) -> Result<Key, String> {
    host_private_key(name, &format!("{what} is sealed with {name};"))
}

fn sealing_key() -> Result<Key, String> {
    let name = key_name(env_value("SPAWN_BACKUP_SEAL_KEY").as_deref())
        .map_err(|rule| format!("SPAWN_BACKUP_SEAL_KEY {rule}"))?;
    host_private_key(&name, &format!("the sealing key {name}:"))
}

fn record_key(record_type: &str, event_id: i64, record: &Value) -> Result<String, String> {
    let refused =
        |rule: String| format!("the sealed_with of {record_type} record {event_id} {rule}");
    match &record["sealed_with"] {
        Value::Null => key_name(None),
        Value::String(name) => key_name(Some(name)).map_err(refused),
        _ => Err(refused(KEY_NAME_RULE.to_string())),
    }
}

fn object_key(object: &str, headers: &str) -> Result<String, String> {
    key_name(header_value(headers, "x-amz-meta-spawn-seal").as_deref())
        .map_err(|rule| format!("the x-amz-meta-spawn-seal of {object} {rule}"))
}

fn same_key(record: &str, object: &str) -> Result<(), String> {
    (record == object)
        .then_some(())
        .ok_or_else(|| format!("record says {record}, object says {object}"))
}

fn store_key_file(
    seal: &Result<Key, String>,
    required: bool,
    stand_in: impl FnOnce() -> PathBuf,
) -> Result<PathBuf, String> {
    match seal {
        Ok(key) => Ok(key.file.clone()),
        Err(reason) if required => Err(reason.clone()),
        Err(_) => Ok(stand_in()),
    }
}

fn parse_env_file(text: &str) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((name, value)) = line.split_once('=') {
            let v = value.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|r| r.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')))
                .unwrap_or(v);
            vars.insert(name.trim().to_string(), v.to_string());
        }
    }
    vars
}

fn megabytes(name: &str, default: u64) -> Result<u64, String> {
    match env_value(name) {
        None => Ok(default.saturating_mul(MB)),
        Some(text) => text
            .trim()
            .parse::<u64>()
            .map(|v| v.saturating_mul(MB))
            .map_err(|_| format!("{name}: {text:?} is not a number of megabytes")),
    }
}

fn prefix_value(text: Option<String>) -> Result<String, String> {
    let Some(text) = text else {
        return Ok(String::new());
    };
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    let bad = text.starts_with('/')
        || !text.ends_with('/')
        || !text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
        || text
            .trim_end_matches('/')
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..");
    if bad {
        return Err(format!(
            "SPAWN_BACKUP_PREFIX: {text:?} is not a key prefix (letters, digits, '.', '_', '-' and '/', ending in '/')"
        ));
    }
    Ok(text.to_string())
}

fn resolve_backup_r2(
    cred_dir: Option<&Path>,
    explicit_env_file: Option<PathBuf>,
    home: &Path,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<R2, String> {
    let (vars, is_cred, label) =
        if let Some((_, mut opened)) = crate::config::open_credential_file(cred_dir, CRED_R2)? {
            let bytes = crate::config::read_capped(&mut opened, &format!("credential {CRED_R2}"))?;
            let txt = String::from_utf8(bytes)
                .map_err(|_| format!("credential {CRED_R2} is not valid UTF-8"))?;
            (parse_env_file(&txt), true, format!("credential {CRED_R2}"))
        } else {
            let f = explicit_env_file.unwrap_or_else(|| home.join(".config/spawn/r2.env"));
            let what = format!("the R2 environment {}", f.display());
            let bytes = crate::config::read_capped(private_file(&f, "the R2 environment")?, &what)?;
            let txt = String::from_utf8(bytes).map_err(|_| format!("{what} is not valid UTF-8"))?;
            (parse_env_file(&txt), false, f.display().to_string())
        };
    let get = |name: &str, allow_env: bool| -> Result<String, String> {
        let from_file = vars
            .get(name)
            .filter(|v| !is_cred || !v.trim().is_empty())
            .cloned();
        from_file
            .or_else(|| allow_env.then(|| env_lookup(name)).flatten())
            .ok_or_else(|| {
                if is_cred {
                    format!("{label} is missing {name}")
                } else {
                    format!("{name} is not set in {label}")
                }
            })
    };
    let r2 = R2 {
        endpoint: get("SPAWN_R2_ENDPOINT", true)?,
        bucket: get("SPAWN_R2_BUCKET", true)?,
        access_key: get("SPAWN_R2_ACCESS_KEY_ID", !is_cred)?,
        secret_key: get("SPAWN_R2_SECRET_ACCESS_KEY", !is_cred)?,
    };
    not_locked_forever(&r2.bucket)?;
    Ok(r2)
}

impl Settings {
    fn stored(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    pub(crate) fn from_env(flags: &Flags) -> Result<Self, String> {
        Self::build(flags, Self::backup_r2, false)
    }

    fn backup_r2() -> Result<R2, String> {
        resolve_backup_r2(
            env_value("CREDENTIALS_DIRECTORY").as_deref().map(Path::new),
            env_value("SPAWN_R2_ENV_FILE").map(PathBuf::from),
            &home(),
            env_value,
        )
    }

    pub(crate) fn with_r2(
        flags: &Flags,
        r2: impl FnOnce() -> Result<R2, String>,
    ) -> Result<Self, String> {
        Self::build(flags, r2, true)
    }

    fn build(
        flags: &Flags,
        r2: impl FnOnce() -> Result<R2, String>,
        key_required: bool,
    ) -> Result<Self, String> {
        let root = workspace_root(flags)
            .map(PathBuf::from)
            .ok_or_else(|| "--root or SPAWN_WORKSPACE_ROOT is required".to_string())?;
        let seal = sealing_key();
        let key_file = store_key_file(&seal, key_required, || {
            key_on_host("k1").map_or_else(|_| key_dir().join("backup.key.k1"), |k| k.file)
        })?;
        let r2 = r2()?;
        let prefix = prefix_value(env_value("SPAWN_BACKUP_PREFIX"))?;
        let limit_bytes = megabytes("SPAWN_BACKUP_R2_LIMIT_MB", DEFAULT_LIMIT_MB)?;
        let alert_bytes = megabytes("SPAWN_BACKUP_R2_ALERT_MB", DEFAULT_ALERT_MB)?;
        if alert_bytes > limit_bytes {
            return Err(format!(
                "SPAWN_BACKUP_R2_ALERT_MB ({alert_bytes} bytes) is above SPAWN_BACKUP_R2_LIMIT_MB ({limit_bytes} bytes)"
            ));
        }
        let transcript_days = match env_value("SPAWN_BACKUP_TRANSCRIPT_DAYS") {
            None => 14,
            Some(t) => t.trim().parse::<i64>().map_err(|_| {
                format!("SPAWN_BACKUP_TRANSCRIPT_DAYS: {t:?} is not a number of days")
            })?,
        };
        Ok(Self {
            root,
            key_file,
            seal,
            r2,
            pg_bin: env_value("SPAWN_BACKUP_PG_BIN").map(PathBuf::from),
            compress: env_or("SPAWN_BACKUP_DUMP_COMPRESS", "zstd:9"),
            transcript_days,
            limit_bytes,
            alert_bytes,
            prefix,
            drill_url: drill_database_url()?,
        })
    }

    fn pg_tool(&self, name: &str) -> PathBuf {
        self.pg_bin
            .as_ref()
            .map_or_else(|| PathBuf::from(name), |dir| dir.join(name))
    }
}

fn r2_bucket_name(name: &str) -> bool {
    let b = name.as_bytes();
    let inner = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (3..=63).contains(&b.len())
        && b.first().is_some_and(inner)
        && b.last().is_some_and(inner)
        && b.iter().all(|c| inner(c) || *c == b'-')
}

fn not_locked_forever(bucket: &str) -> Result<(), String> {
    if !r2_bucket_name(bucket) {
        return Err(
            "refused: SPAWN_R2_BUCKET is not an R2 bucket name as given (3 to 63 lower-case letters, digits and -, no space): nothing is sent"
                .to_string(),
        );
    }
    if store::locked_forever(bucket) {
        return Err(
            "refused: SPAWN_R2_BUCKET names the keep bucket (locked for good); spawn backup never writes there, only spawn store does"
                .to_string(),
        );
    }
    Ok(())
}

fn home() -> PathBuf {
    env_value("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

struct Lock(File);

impl Lock {
    fn acquire(root: &Path) -> Result<Self, String> {
        let path = root.join(".backup.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .and_then(|f| f.lock().map(|()| f))
            .map_err(|e| format!("the lock {}: {e}", path.display()))?;
        Ok(Self(file))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(what: &str) -> Result<Self, String> {
        Self::new_in(&std::env::temp_dir(), &format!("spawn-{what}"))
    }

    fn new_in(parent: &Path, name: &str) -> Result<Self, String> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for attempt in 0..10u32 {
            let path = parent.join(format!(
                "{name}-{}-{}{attempt}",
                std::process::id(),
                random_hex(4)?
            ));
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err("cannot make a scratch directory".to_string())
    }

    fn join(&self, name: impl AsRef<Path>) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; bytes];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(hex(&buf))
}

fn file_len(path: &Path) -> Result<u64, String> {
    fs::metadata(path)
        .map(|m| m.len())
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub(super) fn stream_sha256(
    path: &Path,
    mut copy: Option<&mut File>,
    limit: Option<u64>,
) -> std::io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let max_read = limit.map_or(buf.len(), |l| {
            usize::try_from(l.saturating_sub(total).min(buf.len() as u64)).unwrap_or(buf.len())
        });
        if max_read == 0 {
            break;
        }
        let n = file.read(&mut buf[..max_read])?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        if let Some(dst) = copy.as_deref_mut() {
            dst.write_all(&buf[..n])?;
        }
        total += n as u64;
    }
    Ok((hex(&hasher.finalize()), total))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    stream_sha256(path, None, None)
        .map(|(h, _)| h)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn md5_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut md5 = Md5::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        md5.update(&buf[..n]);
    }
    Ok(md5.finalize_hex())
}

/// Streaming MD5 (RFC 1321) so large files are hashed in fixed chunks
/// rather than read whole into memory.
struct Md5 {
    state: [u32; 4],
    buffer: [u8; 64],
    buffered: usize,
    length: u64,
}

impl Md5 {
    fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            buffer: [0; 64],
            buffered: 0,
            length: 0,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len() as u64);
        let mut data = bytes;
        if self.buffered > 0 {
            let take = data.len().min(64 - self.buffered);
            self.buffer[self.buffered..self.buffered + take].copy_from_slice(&data[..take]);
            self.buffered += take;
            data = &data[take..];
            if self.buffered == 64 {
                self.compress();
                self.buffered = 0;
            }
        }
        while data.len() >= 64 {
            self.buffer.copy_from_slice(&data[..64]);
            self.compress();
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_length = self.length.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffered != 56 {
            self.update(&[0]);
        }
        self.update(&bit_length.to_le_bytes());
        let mut out = [0u8; 16];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        hex(&out)
    }

    #[allow(clippy::unreadable_literal, clippy::many_single_char_names)]
    fn compress(&mut self) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
            0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
            0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
            0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
            0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
            0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
            0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
            0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
            0xeb86d391,
        ];
        let mut m = [0u32; 16];
        for (i, w) in self.buffer.chunks_exact(4).enumerate() {
            m[i] = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        }
        let (mut a, mut b, mut c, mut d) =
            (self.state[0], self.state[1], self.state[2], self.state[3]);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let next_b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            (a, b, c, d) = (d, next_b, b, c);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

#[cfg(test)]
pub(crate) fn md5_hex(bytes: &[u8]) -> String {
    let mut md5 = Md5::new();
    md5.update(bytes);
    md5.finalize_hex()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) day: i64,
    pub(crate) monday: i64,
    pub(crate) text: [char; 15],
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

impl Stamp {
    pub(crate) fn at(ms: i64) -> Self {
        let secs = ms.div_euclid(1000);
        let day = secs.div_euclid(86_400);
        let rest = secs.rem_euclid(86_400);
        let (y, m, d) = spawn_core::automation::tz::civil_from_days(day);
        let s = format!(
            "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
            rest / 3600,
            rest % 3600 / 60,
            rest % 60
        );
        let mut text = ['0'; 15];
        for (slot, c) in text.iter_mut().zip(s.chars()) {
            *slot = c;
        }
        Self {
            day,
            monday: day - (day + 3).rem_euclid(7),
            text,
        }
    }

    pub(crate) fn text(&self) -> String {
        self.text.iter().collect()
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        for start in 0..text.len().saturating_sub(14) {
            let Some(cand) = text.get(start..start + 15) else {
                continue;
            };
            let b = cand.as_bytes();
            if b[8] != b'-' || !b[..8].iter().chain(&b[9..]).all(u8::is_ascii_digit) {
                continue;
            }
            let num = |a, z| cand.get(a..z).and_then(|p| p.parse().ok()).unwrap_or(0);
            let day = days_from_civil(num(0, 4), num(4, 6), num(6, 8));
            let secs = num(9, 11) * 3600 + num(11, 13) * 60 + num(13, 15);
            let ms = (day * 86_400 + secs) * 1000;
            if ms >= 0 {
                return Some(Self::at(ms));
            }
        }
        None
    }
}

pub(crate) fn bundle_name(tier: &str, now_ms: i64, extension: &str, random: &str) -> String {
    format!(
        "bundles/{tier}/spawn-bundle-{}-{:03}-{random}.{extension}.gpg",
        Stamp::at(now_ms).text(),
        now_ms.rem_euclid(1000)
    )
}

pub(crate) fn within_limit(held: u64, written: u64, copy: u64, limit: u64) -> bool {
    held.saturating_add(written).saturating_add(copy) <= limit
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tier {
    Hourly,
    Daily,
    Weekly,
}

impl Tier {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Hourly => "hourly",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }

    pub(crate) fn key(self, stamp: &str) -> String {
        format!("postgres/{}/spawn-{stamp}.dump.gpg", self.name())
    }
}

pub(crate) fn tiers_for(now: Stamp, earlier: &[Stamp]) -> Vec<Tier> {
    let mut tiers = vec![Tier::Hourly];
    if !earlier.iter().any(|s| s.day == now.day) {
        tiers.push(Tier::Daily);
    }
    if !earlier.iter().any(|s| s.monday == now.monday) {
        tiers.push(Tier::Weekly);
    }
    tiers
}

pub(crate) fn full_bundle(now: Stamp, earlier: &[(Stamp, bool, i64)], now_ms: i64) -> bool {
    let fresh = earlier.iter().any(|(s, f, _)| *f && s.monday == now.monday);
    let recent = earlier
        .iter()
        .any(|(_, f, at)| *f && now_ms.saturating_sub(*at) < 7 * 86_400_000);
    !fresh || !recent
}

pub(crate) fn transcript_offset(base: Option<u64>, size: u64) -> u64 {
    base.filter(|&b| size >= b).unwrap_or(0)
}

pub(crate) fn copy_events(text: &str) -> (i64, i64) {
    let (mut inside, mut col, mut rows, mut max) = (false, 0usize, 0i64, 0i64);
    for line in text.lines() {
        if !inside {
            if line.starts_with("COPY ") && line.contains("spawn_events") {
                col = line
                    .split_once('(')
                    .and_then(|(_, r)| r.split_once(')'))
                    .map_or("", |(i, _)| i)
                    .split(',')
                    .position(|n| n.trim() == "id")
                    .unwrap_or(0);
                inside = true;
            }
            continue;
        }
        if line == "\\." {
            break;
        }
        rows += 1;
        if let Some(id) = line
            .split('\t')
            .nth(col)
            .and_then(|f| f.trim().parse::<i64>().ok())
        {
            max = max.max(id);
        }
    }
    (rows, max)
}

pub(crate) fn suspect(events: i64, bytes: u64, previous: Option<(i64, u64)>) -> Option<String> {
    let (prev_events, prev_bytes) = previous?;
    if events < prev_events {
        return Some(format!(
            "it holds {events} events, fewer than the newest good dump's {prev_events}"
        ));
    }
    if bytes.saturating_mul(2) < prev_bytes {
        return Some(format!(
            "it is {bytes} bytes, under half the newest good dump's {prev_bytes}"
        ));
    }
    None
}

#[cfg(test)]
pub(crate) fn parse_listing(xml: &str) -> (Vec<(String, u64)>, Option<String>) {
    let (entries, token) = parse_listing_tagged(xml);
    (
        entries.into_iter().map(|l| (l.key, l.size)).collect(),
        token,
    )
}

pub(crate) fn parse_listing_tagged(xml: &str) -> (Vec<store::Listed>, Option<String>) {
    let mut entries = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Contents>") {
        let block = &rest[start + "<Contents>".len()..];
        let Some(end) = block.find("</Contents>") else {
            break;
        };
        let body = &block[..end];
        let key = between(body, "<Key>", "</Key>").unwrap_or_default();
        let size = between(body, "<Size>", "</Size>")
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0);
        let etag = between(body, "<ETag>", "</ETag>")
            .unwrap_or_default()
            .replace("&quot;", "")
            .replace('"', "")
            .trim()
            .to_ascii_lowercase();
        if !key.is_empty() {
            entries.push(store::Listed { key, size, etag });
        }
        rest = &block[end + "</Contents>".len()..];
    }
    let token = (between(xml, "<IsTruncated>", "</IsTruncated>").as_deref() == Some("true"))
        .then(|| between(xml, "<NextContinuationToken>", "</NextContinuationToken>"))
        .flatten();
    (entries, token)
}

fn between(text: &str, open: &str, close: &str) -> Option<String> {
    let rest = &text[text.find(open)? + open.len()..];
    Some(rest[..rest.find(close)?].to_string())
}

fn output(mut command: Command, what: &str) -> Result<(bool, String, String), String> {
    let out = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{what}: {e}"))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn run_ok(command: Command, what: &str, err_prefix: &str) -> Result<String, String> {
    let (ok, stdout, stderr) = output(command, what)?;
    if ok {
        Ok(stdout)
    } else {
        Err(format!("{err_prefix}: {}", stderr.trim()))
    }
}

pub(crate) fn store_command(arguments: &[String]) -> Result<i32, String> {
    store::command(arguments).or_else(|e| {
        if is_credential_error(&e) {
            eprintln!("spawn store: {e}");
            Ok(CREDENTIAL_EXIT_CODE)
        } else {
            Err(e)
        }
    })
}

pub(crate) fn command(arguments: &[String]) -> Result<i32, String> {
    let Some(verb) = arguments.first() else {
        return Err(USAGE.to_string());
    };
    if verb == "cas" {
        return recoverable::command(&arguments[1..]);
    }
    let switches: &[&str] = if verb == "restore-drill" {
        &["keep"]
    } else {
        &[]
    };
    let flags = Flags::parse_with_switches(&arguments[1..], switches)
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    match verb.as_str() {
        "dump" => dump(&flags),
        "bundle" => bundle(&flags),
        "verify" => verify(&flags),
        "restore-drill" => restore_drill::restore_drill(&flags),
        other => return Err(format!("unknown backup command {other}\n{USAGE}")),
    }
    .or_else(|e| {
        if is_credential_error(&e) {
            eprintln!("spawn backup {verb}: {e}");
            Ok(CREDENTIAL_EXIT_CODE)
        } else {
            Err(e)
        }
    })
}

fn load_sealing_settings(flags: &Flags, verb: &str) -> Result<(Settings, Key), i32> {
    let refuse = |reason: String| {
        eprintln!("spawn backup {verb}: {reason}");
        record_refusal(verb, &reason);
        config_exit_code(&reason)
    };
    let settings = Settings::from_env(flags).map_err(refuse)?;
    let seal = settings.seal.clone().map_err(refuse)?;
    Ok((settings, seal))
}

fn encrypt_and_verify(
    seal: &Key,
    raw: &Path,
    encrypted: &Path,
    back: &Path,
    expected_sha: &str,
    mismatch_err: &str,
) -> Result<u64, String> {
    encrypt_with(seal, raw, encrypted)?;
    let stored_bytes = file_len(encrypted)?;
    decrypt_with(seal, encrypted, back)?;
    if sha256_file(back)? != expected_sha {
        return Err(mismatch_err.to_string());
    }
    Ok(stored_bytes)
}

fn elapsed_ms(started: Instant) -> i64 {
    i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)
}

type UploadOutcome = (Vec<String>, Vec<String>, Vec<Value>, u64);

fn print_alert_and_keys(
    settings: &Settings,
    held: u64,
    written: u64,
    keys: &[String],
) -> (bool, String) {
    let over_alert = held.saturating_add(written) > settings.alert_bytes;
    if over_alert {
        println!(
            "R2 holds {} bytes, over the alert at {}",
            held.saturating_add(written),
            settings.alert_bytes
        );
    }
    let stored_list = if keys.is_empty() {
        "nothing".to_string()
    } else {
        keys.join(", ")
    };
    (over_alert, stored_list)
}

fn upload_dump_tiers(
    settings: &Settings,
    seal: &Key,
    encrypted: &Path,
    sha256: &str,
    (events, stored_bytes, held): (i64, u64, u64),
    plan: Vec<(String, Option<&str>, &str)>,
) -> Result<UploadOutcome, String> {
    let (mut keys, mut tiers, mut skipped, mut written) =
        (Vec::new(), Vec::new(), Vec::new(), 0u64);
    for (key, tier_out, skip_label) in plan {
        if !within_limit(held, written, stored_bytes, settings.limit_bytes) {
            skipped.push(skip(skip_label, held, written, stored_bytes, settings));
            continue;
        }
        put_object(settings, &key, encrypted, sha256, events, &seal.name)?;
        written = written.saturating_add(stored_bytes);
        keys.push(key);
        if let Some(t) = tier_out {
            tiers.push(t.to_string());
        }
    }
    Ok((keys, tiers, skipped, written))
}

type PriorDumps = (Vec<Stamp>, Option<(i64, u64)>);

fn dump_prior_history(
    store: &PostgresStore,
    prefix: &str,
    now_ms: i64,
) -> Result<PriorDumps, String> {
    let prior: Vec<(Stamp, i64, u64, bool)> = dump_records(store, prefix, now_ms)?
        .iter()
        .filter_map(|e| {
            let r = &e.record;
            Some((
                Stamp::parse(r["keys"].as_array()?.first()?.as_str()?)?,
                r["events"].as_i64()?,
                r["bytes"].as_u64()?,
                r["suspect"].as_bool().unwrap_or(false),
            ))
        })
        .collect();
    let earlier = prior.iter().filter(|x| !x.3).map(|x| x.0).collect();
    let newest_good = prior.iter().rfind(|x| !x.3).map(|x| (x.1, x.2));
    Ok((earlier, newest_good))
}

fn dump(flags: &Flags) -> Result<i32, String> {
    let started = Instant::now();
    let (settings, seal) = match load_sealing_settings(flags, "dump") {
        Ok(pair) => pair,
        Err(code) => return Ok(code),
    };
    let _lock = Lock::acquire(&settings.root)?;
    let store = open_store()?;
    let url = parse_pg_url(database_url_secret()?.expose_secret())?;
    let now_ms = store.now_ms().map_err(|e| e.to_string())?;
    let now = Stamp::at(now_ms);
    let (earlier, newest_good) = dump_prior_history(&store, &settings.prefix, now_ms)?;
    let scratch = Scratch::new("backup-dump")?;
    let (raw, encrypted) = (scratch.join("dump"), scratch.join("dump.gpg"));
    let dump_started = Instant::now();
    pg_dump(&settings, &url, &raw)?;
    let dump_ms = elapsed_ms(dump_started);
    let bytes = file_len(&raw)?;
    let (events, max_event_id) = count_events(&settings, &scratch, &raw)?;
    let sha256 = sha256_file(&raw)?;
    let stored_bytes = encrypt_and_verify(
        &seal,
        &raw,
        &encrypted,
        &scratch.join("dump.back"),
        &sha256,
        "the encrypted copy does not decrypt to the dump",
    )?;
    let held = held_backup_bytes(&settings)?;
    let upload_started = Instant::now();
    let dropped = suspect(events, bytes, newest_good);
    let accepted = dropped.is_some() && env_or("SPAWN_BACKUP_ACCEPT_DROP", "0") == "1";
    let suspect_reason = dropped.clone().filter(|_| !accepted);
    let upload_plan: Vec<(String, Option<&str>, &str)> = if suspect_reason.is_some() {
        vec![(
            settings.stored(&format!("postgres/suspect/spawn-{}.dump.gpg", now.text())),
            None,
            "suspect",
        )]
    } else {
        tiers_for(now, &earlier)
            .into_iter()
            .map(|t| {
                (
                    settings.stored(&t.key(&now.text())),
                    Some(t.name()),
                    t.name(),
                )
            })
            .collect()
    };
    let (keys, tiers, skipped, written) = upload_dump_tiers(
        &settings,
        &seal,
        &encrypted,
        &sha256,
        (events, stored_bytes, held),
        upload_plan,
    )?;
    let over_alert = held.saturating_add(written) > settings.alert_bytes;
    let mut record = json!({
        "type": "backup.dumped", "sealed_with": seal.name, "keys": keys, "tiers": tiers,
        "skipped": skipped, "sha256": sha256, "bytes": bytes, "stored_bytes": stored_bytes,
        "events": events, "max_event_id": max_event_id, "held_bytes": held,
        "written_bytes": written, "alert_bytes": settings.alert_bytes,
        "limit_bytes": settings.limit_bytes, "over_alert": over_alert,
        "dump_ms": dump_ms, "upload_ms": elapsed_ms(upload_started), "duration_ms": elapsed_ms(started),
    });
    if accepted {
        eprintln!(
            "spawn backup dump: accepted by SPAWN_BACKUP_ACCEPT_DROP: {}",
            dropped.as_deref().unwrap_or_default()
        );
        record["accepted"] = dropped.map_or(Value::Null, Value::String);
    } else if let Some(reason) = &suspect_reason {
        record["suspect"] = json!(reason);
    }
    store
        .backup_record(&record)
        .map_err(|e| format!("backup.dumped: {e}"))?;
    let (_, stored_list) = print_alert_and_keys(&settings, held, written, &keys);
    println!(
        "spawn backup dump: {events} events (max id {max_event_id}), {bytes} bytes, {stored_list} stored"
    );
    if suspect_reason.is_some() {
        Ok(3)
    } else if !keys
        .iter()
        .any(|k| k.starts_with(&settings.stored("postgres/hourly/")))
    {
        Ok(4)
    } else {
        Ok(0)
    }
}

fn skip(tier: &str, held: u64, written: u64, copy: u64, settings: &Settings) -> Value {
    json!({
        "tier": tier,
        "reason": format!(
            "the limit: {held} held, {written} written by this run and {copy} for this copy pass {} bytes",
            settings.limit_bytes
        ),
    })
}

fn record_refusal(verb: &str, reason: &str) {
    let Ok(store) = open_store() else {
        return;
    };
    let record = if verb == "bundle" {
        json!({
            "type": "backup.bundled", "kind": "incremental", "base_event_id": null,
            "keys": [], "tiers": [], "skipped": [{"tier": "incr", "reason": reason}],
            "sha256": "", "bytes": 0, "stored_bytes": 0, "repos": [], "missing": [],
            "transcripts": {"files": 0, "bytes": 0, "sizes": {}},
            "held_bytes": 0, "written_bytes": 0, "alert_bytes": 0, "limit_bytes": 0,
            "over_alert": false, "duration_ms": 0,
        })
    } else {
        json!({
            "type": "backup.dumped", "keys": [], "tiers": [],
            "skipped": [{"tier": "hourly", "reason": reason}],
            "sha256": "", "bytes": 0, "stored_bytes": 0, "events": 0, "max_event_id": 0,
            "held_bytes": 0, "written_bytes": 0, "alert_bytes": 0, "limit_bytes": 0,
            "over_alert": false, "dump_ms": 0, "upload_ms": 0,
        })
    };
    let _ = store.backup_record(&record);
}

fn our_record(prefix: &str, record: &Value) -> bool {
    record["keys"].as_array().is_some_and(|keys| {
        !keys.is_empty()
            && keys.iter().all(|k| {
                k.as_str()
                    .and_then(|k| k.strip_prefix(prefix))
                    .is_some_and(|k| k.starts_with("postgres/") || k.starts_with("bundles/"))
            })
    })
}

struct BackupRecord {
    event_id: i64,
    at_ms: i64,
    record: Value,
}
type DumpRecord = BackupRecord;
type BundleRecord = BackupRecord;

fn fetch_records(store: &PostgresStore, kind: &str, now_ms: i64) -> Result<Value, String> {
    store
        .backup_records(kind, now_ms.saturating_sub(400 * 86_400_000), 10_000)
        .map_err(|e| e.to_string())
}

fn read_records(prefix: &str, records: &Value) -> Vec<BackupRecord> {
    records
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| our_record(prefix, &e["record"]))
        .map(|e| BackupRecord {
            event_id: e["event_id"].as_i64().unwrap_or_default(),
            at_ms: e["at_ms"].as_i64().unwrap_or_default(),
            record: e["record"].clone(),
        })
        .collect()
}

fn dump_records(
    store: &PostgresStore,
    prefix: &str,
    now_ms: i64,
) -> Result<Vec<DumpRecord>, String> {
    Ok(read_records(
        prefix,
        &fetch_records(store, "backup.dumped", now_ms)?,
    ))
}

fn bundle_records(
    store: &PostgresStore,
    prefix: &str,
    now_ms: i64,
) -> Result<Vec<BundleRecord>, String> {
    Ok(read_records(
        prefix,
        &fetch_records(store, "backup.bundled", now_ms)?,
    ))
}

#[cfg(test)]
fn read_dump_records(prefix: &str, records: &Value) -> Vec<DumpRecord> {
    read_records(prefix, records)
}

#[cfg(test)]
fn read_bundle_records(prefix: &str, records: &Value) -> Vec<BundleRecord> {
    read_records(prefix, records)
}

fn pg_dump(settings: &Settings, url: &PgUrl, out: &Path) -> Result<(), String> {
    let mut cmd = Command::new(settings.pg_tool("pg_dump"));
    cmd.args(["-Fc", "--no-owner", "--no-acl"]);
    if !settings.compress.trim().is_empty() {
        cmd.arg("-Z").arg(&settings.compress);
    }
    cmd.arg("-d")
        .arg(if url.database.is_empty() {
            "postgres"
        } else {
            &url.database
        })
        .arg("-f")
        .arg(out)
        .envs(url.env());
    run_ok(cmd, "pg_dump", "pg_dump")?;
    Ok(())
}

fn count_events(settings: &Settings, scratch: &Scratch, dump: &Path) -> Result<(i64, i64), String> {
    let sql_path = scratch.join("events.sql");
    let mut cmd = Command::new(settings.pg_tool("pg_restore"));
    cmd.args(["-a", "-t", "spawn_events", "-f"])
        .arg(&sql_path)
        .arg(dump);
    run_ok(cmd, "pg_restore", "pg_restore (to count the archive)")?;
    let text = fs::read_to_string(&sql_path).map_err(|e| format!("the archive's events: {e}"))?;
    Ok(copy_events(&text))
}

fn gpg(settings: &Settings, decrypting: bool, input: &Path, out: &Path) -> Result<(), String> {
    gpg_with(&settings.key_file, decrypting, "none", input, out)
}

fn gpg_with(
    key_file: &Path,
    decrypting: bool,
    compress: &str,
    input: &Path,
    out: &Path,
) -> Result<(), String> {
    let key = private_file(key_file, "the backup key")?;
    let mut cmd = Command::new("gpg");
    cmd.args([
        "--batch",
        "--yes",
        "--quiet",
        "--no-tty",
        "--pinentry-mode",
        "loopback",
        "--no-symkey-cache",
        "--passphrase-fd",
        "0",
    ])
    .stdin(Stdio::from(key));
    if decrypting {
        cmd.arg("--output").arg(out).arg("--decrypt").arg(input);
    } else {
        cmd.args([
            "--symmetric",
            "--cipher-algo",
            "AES256",
            "--compress-algo",
            compress,
        ])
        .arg("--output")
        .arg(out)
        .arg(input);
    }
    let out_res = cmd.output().map_err(|e| format!("gpg: {e}"))?;
    if !out_res.status.success() {
        return Err(format!(
            "gpg: {}",
            String::from_utf8_lossy(&out_res.stderr).trim()
        ));
    }
    Ok(())
}

fn decrypt(settings: &Settings, input: &Path, out: &Path) -> Result<(), String> {
    gpg(settings, true, input, out)
}
fn encrypt_with(key: &Key, input: &Path, out: &Path) -> Result<(), String> {
    gpg_with(&key.file, false, "none", input, out)
}
fn decrypt_with(key: &Key, input: &Path, out: &Path) -> Result<(), String> {
    gpg_with(&key.file, true, "none", input, out)
}
fn seal(settings: &Settings, input: &Path, out: &Path) -> Result<(), String> {
    gpg_with(&settings.key_file, false, "zlib", input, out)
}

struct Response {
    status: u16,
    body: Vec<u8>,
    headers: String,
}

/// One bucket request: `key` under the bucket (`""` lists it), raw query
/// pairs, headers sent and signed, and other curl options (`upload-file`, ...).
struct Req<'a> {
    method: &'a str,
    key: &'a str,
    query: &'a [(&'a str, &'a str)],
    headers: &'a [(&'a str, &'a str)],
    options: &'a str,
}

impl<'a> Req<'a> {
    const fn new(method: &'a str, key: &'a str) -> Self {
        Self {
            method,
            key,
            query: &[],
            headers: &[],
            options: "",
        }
    }
}

/// Plain curl options for `req`, signed here with SigV4 so any curl (even
/// Debian 10's 7.64, which ignores `aws-sigv4`) sends the same request and
/// the secret key never reaches curl.
fn curl_config(
    settings: &Settings,
    req: &Req<'_>,
    body_file: &Path,
    headers_file: &Path,
    now: u64,
) -> Result<String, String> {
    let r2 = &settings.r2;
    curl_proto_for(&r2.endpoint)?;
    let endpoint = r2.endpoint.trim_end_matches('/');
    let (scheme, rest) = endpoint.split_once("://").unwrap_or(("https", endpoint));
    let (host, base) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let path = format!("{base}/{}/{}", r2.bucket, req.key);
    let signed = SigV4 {
        host,
        region: "auto",
        service: "s3",
        access_key_id: &r2.access_key,
        secret_access_key: &r2.secret_key,
    }
    .sign_headers(
        req.method,
        &path,
        req.query,
        req.headers,
        "UNSIGNED-PAYLOAD",
        now,
    );
    let query = canonical_query_string(req.query);
    let url = format!(
        "{scheme}://{host}{}{}{query}",
        uri_encode(&path, false),
        if query.is_empty() { "" } else { "?" }
    );
    let mut cfg = format!(
        "silent\nshow-error\nnoproxy = \"127.0.0.1,localhost,::1\"\nmax-time = \"600\"\n\
connect-timeout = \"20\"\nurl = {}\noutput = {}\ndump-header = {}\n\
write-out = \"%{{http_code}}\"\n{}",
        curl_config_quoted("R2 url", &url)?,
        curl_config_quoted("R2 output", &body_file.display().to_string())?,
        curl_config_quoted("R2 dump-header", &headers_file.display().to_string())?,
        if req.method == "HEAD" { "head\n" } else { "" },
    );
    let signed = signed.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    for (name, value) in [("Host", host)]
        .into_iter()
        .chain(req.headers.iter().copied())
        .chain(signed)
    {
        let _ = writeln!(
            cfg,
            "header = {}",
            curl_config_quoted("R2 header", &format!("{name}: {value}"))?
        );
    }
    cfg.push_str(req.options);
    Ok(cfg)
}

fn bucket_request(settings: &Settings, req: &Req<'_>) -> Result<Response, String> {
    let scratch = Scratch::new("curl")?;
    let (body_file, headers_file) = (scratch.join("body"), scratch.join("headers"));
    let status = run_curl(settings, req, &body_file, &headers_file)?;
    Ok(Response {
        status,
        body: fs::read(&body_file).unwrap_or_default(),
        headers: fs::read_to_string(&headers_file).unwrap_or_default(),
    })
}

fn run_curl(
    settings: &Settings,
    req: &Req<'_>,
    body_file: &Path,
    headers_file: &Path,
) -> Result<u16, String> {
    let now = u64::try_from(spawn_unix_seconds()).unwrap_or(0);
    let proto = curl_proto_for(&settings.r2.endpoint)?;
    let config = curl_config(settings, req, body_file, headers_file, now)?;
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--proto",
            proto,
            "--proto-redir",
            "=https",
            "--max-redirs",
            "0",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(config.as_bytes())
            .map_err(|e| format!("curl: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl: exit {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .trim()
        .lines()
        .last()
        .and_then(|l| l.trim().parse::<u16>().ok())
        .ok_or_else(|| format!("curl: no status in its output ({})", stdout.trim()))
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (h, v) = line.split_once(':')?;
        h.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_string())
    })
}

fn list_objects(
    settings: &Settings,
    prefix: Option<&str>,
    max_pages: usize,
) -> Result<Vec<store::Listed>, String> {
    let mut keys = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..max_pages {
        let query = listing_query(prefix, token.as_deref());
        let response = bucket_request(
            settings,
            &Req {
                query: &query,
                ..Req::new("GET", "")
            },
        )?;
        if response.status != 200 {
            let label = prefix.map_or_else(
                || "ListObjectsV2".to_string(),
                |p| format!("ListObjectsV2 {p}"),
            );
            return Err(format!(
                "{label} answered {}: {}",
                response.status,
                first_line(&String::from_utf8_lossy(&response.body))
            ));
        }
        let (page, next) = parse_listing_tagged(&String::from_utf8_lossy(&response.body));
        keys.extend(
            page.into_iter()
                .filter(|l| prefix.is_none_or(|p| l.key.starts_with(p))),
        );
        match next {
            Some(next) => token = Some(next),
            None => return Ok(keys),
        }
    }
    Err("ListObjectsV2 did not end".to_string())
}

const BACKUP_BUDGET_SUBPREFIXES: [&str; 2] = ["postgres/", "bundles/"];

fn backup_budget_prefixes(settings: &Settings) -> Vec<String> {
    BACKUP_BUDGET_SUBPREFIXES
        .iter()
        .map(|sub| settings.stored(sub))
        .collect()
}

fn held_backup_bytes(settings: &Settings) -> Result<u64, String> {
    let mut total = 0u64;
    for prefix in backup_budget_prefixes(settings) {
        let entries = list_objects(settings, Some(&prefix), 10_000)?;
        for entry in entries {
            total = total.saturating_add(entry.size);
        }
    }
    Ok(total)
}

fn list_prefix(settings: &Settings, prefix: &str) -> Result<Vec<store::Listed>, String> {
    list_objects(settings, Some(prefix), 100_000)
}

fn listing_query<'a>(prefix: Option<&'a str>, token: Option<&'a str>) -> Vec<(&'a str, &'a str)> {
    let mut query = vec![("list-type", "2"), ("max-keys", "1000")];
    query.extend(token.map(|t| ("continuation-token", t)));
    query.extend(prefix.map(|p| ("prefix", p)));
    query
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

fn compress_bundle(scratch: &Path, tar: &Path) -> Result<(PathBuf, &'static str), String> {
    for (program, args, ext) in [
        ("zstd", &["-q", "-3", "-f", "-o"][..], "tar.zst"),
        ("gzip", &["-6", "-c", "-n"][..], "tar.gz"),
    ] {
        let out = scratch.join(ext);
        let mut cmd = Command::new(program);
        if program == "gzip" {
            let file = File::create(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            cmd.args(args).arg(tar).stdout(Stdio::from(file));
        } else {
            cmd.args(args).arg(&out).arg(tar);
        }
        match cmd.output() {
            Ok(run) if run.status.success() => return Ok((out, ext)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(run) => {
                return Err(format!(
                    "{program}: {}",
                    String::from_utf8_lossy(&run.stderr).trim()
                ));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    }
    let plain = scratch.join("tar");
    fs::copy(tar, &plain).map_err(|e| format!("{}: {e}", plain.display()))?;
    Ok((plain, "tar"))
}

fn bundle_compression(magic: &[u8]) -> &'static str {
    match magic {
        [0x1f, 0x8b, ..] => "gzip",
        [0x28, 0xb5, 0x2f, 0xfd, ..] => "zstd",
        _ => "plain",
    }
}

fn decompress_bundle(scratch: &Path, archive: &Path) -> Result<(PathBuf, &'static str), String> {
    let mut magic = Vec::with_capacity(4);
    File::open(archive)
        .and_then(|f| f.take(4).read_to_end(&mut magic))
        .map_err(|e| format!("{}: {e}", archive.display()))?;
    let compression = bundle_compression(&magic);
    let tar = scratch.join("bundle.tar");
    let Some((program, args)) = (match compression {
        "gzip" => Some(("gzip", &["-dc"][..])),
        "zstd" => Some(("zstd", &["-q", "-dc"][..])),
        _ => None,
    }) else {
        fs::copy(archive, &tar).map_err(|e| format!("{}: {e}", tar.display()))?;
        return Ok((tar, compression));
    };
    let out = File::create(&tar).map_err(|e| format!("{}: {e}", tar.display()))?;
    let mut cmd = Command::new(program);
    cmd.args(args).arg(archive).stdout(Stdio::from(out));
    run_ok(cmd, program, program)?;
    Ok((tar, compression))
}

fn put_object(
    settings: &Settings,
    key: &str,
    file: &Path,
    sha256: &str,
    events: i64,
    sealed_with: &str,
) -> Result<(), String> {
    put_object_with(settings, key, file, sha256, (events, sealed_with), "")
}

fn sweep_bundle_scratch(root: &Path) {
    let Ok(listing) = fs::read_dir(root) else {
        return;
    };
    let prefix = format!("{BUNDLE_SCRATCH}-");
    for entry in listing.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix)
            && entry.file_type().is_ok_and(|k| k.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

pub(crate) fn bundle_put_seconds(bytes: u64) -> u64 {
    600 + bytes / 100_000
}

fn put_object_with(
    settings: &Settings,
    key: &str,
    file: &Path,
    sha256: &str,
    (events, sealed_with): (i64, &str),
    extra: &str,
) -> Result<(), String> {
    not_locked_forever(&settings.r2.bucket)?;
    let md5 = md5_file(file)?;
    let events = events.to_string();
    let headers = [
        ("Content-Type", "application/octet-stream"),
        ("x-amz-meta-sha256", sha256),
        ("x-amz-meta-spawn-events", &events),
        ("x-amz-meta-spawn-seal", sealed_with),
    ];
    let response = bucket_request(
        settings,
        &Req {
            headers: &headers,
            options: &format!("{}{extra}", upload_option(file)?),
            ..Req::new("PUT", key)
        },
    )?;
    if response.status != 200 {
        return Err(format!(
            "PUT {key} answered {}: {}",
            response.status,
            first_line(&String::from_utf8_lossy(&response.body))
        ));
    }
    let etag = header_value(&response.headers, "etag")
        .unwrap_or_default()
        .trim_matches('"')
        .to_ascii_lowercase();
    if etag != md5 {
        return Err(format!(
            "PUT {key}: the ETag {etag:?} is not the MD5 sent {md5:?}"
        ));
    }
    Ok(())
}

fn put_new_object(
    settings: &Settings,
    key: &str,
    file: &Path,
    sha256: &str,
) -> Result<store::Put, String> {
    let response = bucket_request(
        settings,
        &Req {
            headers: &put_new_headers(settings, sha256),
            options: &upload_option(file)?,
            ..Req::new("PUT", key)
        },
    )?;
    match response.status {
        200 => Ok(store::Put::Written),
        412 => Ok(store::Put::Existed),
        status => Err(format!(
            "PUT {key} answered {status}: {}",
            first_line(&String::from_utf8_lossy(&response.body))
        )),
    }
}

fn put_new_headers<'a>(settings: &'a Settings, sha256: &'a str) -> Vec<(&'a str, &'a str)> {
    let mut headers = vec![
        ("Content-Type", "application/octet-stream"),
        ("If-None-Match", "*"),
        ("x-amz-meta-sha256", sha256),
    ];
    if let Ok(seal) = &settings.seal {
        headers.push(("x-amz-meta-spawn-seal", &seal.name));
    }
    headers
}

fn upload_option(file: &Path) -> Result<String, String> {
    Ok(format!(
        "upload-file = {}\n",
        curl_config_quoted("R2 upload-file", &file.display().to_string())?
    ))
}

fn head_object(settings: &Settings, key: &str) -> Result<Option<store::Head>, String> {
    let response = bucket_request(settings, &Req::new("HEAD", key))?;
    match response.status {
        200 => Ok(Some(store::Head {
            length: header_value(&response.headers, "content-length")
                .and_then(|t| t.parse().ok())
                .unwrap_or(0),
            etag: header_value(&response.headers, "etag")
                .unwrap_or_default()
                .trim_matches('"')
                .to_ascii_lowercase(),
            sha256: header_value(&response.headers, "x-amz-meta-sha256").unwrap_or_default(),
        })),
        404 => Ok(None),
        status => Err(format!("HEAD {key} answered {status}")),
    }
}

fn sealed_alike(earlier: Vec<BundleRecord>, seal: &str) -> Vec<BundleRecord> {
    earlier
        .into_iter()
        .filter(|e| {
            record_key("backup.bundled", e.event_id, &e.record).is_ok_and(|name| name == seal)
        })
        .collect()
}

fn bundle_stamps(earlier: &[BundleRecord]) -> Vec<(Stamp, bool, i64)> {
    earlier
        .iter()
        .filter_map(|e| {
            let key = e.record["keys"].as_array()?.first()?.as_str()?;
            Some((
                Stamp::parse(key)?,
                e.record["kind"].as_str()? == "full",
                e.at_ms,
            ))
        })
        .collect()
}

fn window_files(archive: &Path, now_ms: i64, days: i64) -> Result<Vec<(String, u64)>, String> {
    let cutoff = now_ms.saturating_sub(days.saturating_mul(86_400_000));
    let (mut files, mut stack) = (Vec::new(), vec![archive.to_path_buf()]);
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file()
                && let Ok(modified) = meta.modified()
                && let at_ms = modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
                && at_ms >= cutoff
                && let Ok(rel) = path.strip_prefix(archive)
            {
                files.push((rel.display().to_string().replace('\\', "/"), meta.len()));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn heads_of(source: &str) -> Result<BTreeMap<String, String>, String> {
    let mut cmd = crate::sources::controller_git();
    cmd.args([
        "-C",
        source,
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/heads",
        "refs/tags",
    ]);
    let (ok, stdout, stderr) = output(cmd, "git for-each-ref")?;
    if !ok {
        return Err(stderr.trim().to_string());
    }
    Ok(stdout
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(c, n)| (n.to_string(), c.to_string()))
        .collect())
}

/// Which of `commits` exist in `source`, resolved through one `cat-file --batch-check` process.
fn holds_many(source: &str, commits: &[&str]) -> std::collections::HashSet<String> {
    use std::io::BufRead as _;
    if commits.is_empty() {
        return std::collections::HashSet::new();
    }
    let mut cmd = crate::sources::controller_git();
    cmd.args(["-C", source, "cat-file", "--batch-check"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        return std::collections::HashSet::new();
    };
    if let Some(mut stdin) = child.stdin.take() {
        for commit in commits {
            if writeln!(stdin, "{commit}").is_err() {
                break;
            }
        }
    }
    let mut held = std::collections::HashSet::new();
    if let Some(stdout) = child.stdout.take() {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if !line.ends_with(" missing")
                && let Some((oid, _)) = line.split_once(' ')
            {
                held.insert(oid.to_string());
            }
        }
    }
    let _ = child.wait();
    held
}

#[cfg(test)]
fn holds(source: &str, commit: &str) -> bool {
    holds_many(source, &[commit]).contains(commit)
}

fn source_name(source: &str, taken: &mut BTreeSet<String>, index: usize) -> String {
    let base: String = source
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("source")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = if base.is_empty() {
        format!("source-{index}")
    } else {
        base
    };
    let mut name = base.clone();
    let mut suffix = 1;
    while !taken.insert(name.clone()) {
        name = format!("{base}-{suffix}");
        suffix += 1;
    }
    name
}

struct StagedTranscripts {
    entries: Vec<Value>,
    bytes: u64,
    sizes: serde_json::Map<String, Value>,
    hashes: serde_json::Map<String, Value>,
}

fn stage_transcripts(
    archive: &Path,
    staging: &Path,
    window: &[(String, u64)],
    full: bool,
    base: Option<&BundleRecord>,
) -> Result<StagedTranscripts, String> {
    let mut out = StagedTranscripts {
        entries: Vec::new(),
        bytes: 0,
        sizes: serde_json::Map::new(),
        hashes: serde_json::Map::new(),
    };
    for (path, size) in window {
        out.sizes.insert(path.clone(), json!(size));
        out.hashes.insert(
            path.clone(),
            json!(restore_drill::sha256_prefix(&archive.join(path), *size)?),
        );
        let base_size = base
            .and_then(|b| b.record["transcripts"]["sizes"].get(path))
            .and_then(Value::as_u64);
        let offset = if full {
            0
        } else {
            transcript_offset(base_size, *size)
        };
        if !full && offset >= *size {
            continue;
        }
        let target = staging.join("transcripts").join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        append_slice(&archive.join(path), &target, offset, *size)?;
        out.entries
            .push(json!({"path": path, "offset": offset, "bytes": size - offset, "size": size}));
        out.bytes = out.bytes.saturating_add(size - offset);
    }
    Ok(out)
}

type StagedRepos = (Vec<Value>, Vec<Value>, Vec<String>);

fn stage_repos(
    store: &PostgresStore,
    settings: &Settings,
    scratch: &Scratch,
    staging: &Path,
    sources: &[Value],
    full: bool,
    base: Option<&BundleRecord>,
) -> Result<StagedRepos, String> {
    let (mut repos_record, mut repos_manifest, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    let mut taken = BTreeSet::new();
    let base_repos = base
        .and_then(|b| b.record["repos"].as_array().cloned())
        .unwrap_or_default();

    for (index, source) in sources.iter().enumerate() {
        let Some(source) = source.as_str() else {
            continue;
        };
        let prepared = recoverable::prepare_source_for_bundle(store, &settings.root, source)?;
        let git_dir = prepared.git_dir();
        let heads = match heads_of(git_dir) {
            Ok(h) => h,
            Err(e) => {
                if prepared.is_d6() {
                    return Err(format!("read exported D6 refs for {source}: {e}"));
                }
                missing.push(source.to_string());
                continue;
            }
        };
        if heads.is_empty() {
            repos_record.push(json!({"source": source, "file": Value::Null, "heads": {}, "refs": 0, "bytes": 0, "unchanged": false, "empty": true}));
            repos_manifest.push(json!({"source": source, "file": Value::Null, "heads": {}, "unchanged": false, "empty": true}));
            continue;
        }
        let refs = heads.len();
        let base_heads = base_repos
            .iter()
            .find(|r| r["source"].as_str() == Some(source))
            .and_then(|r| r["heads"].as_object().cloned())
            .unwrap_or_default();
        let not: Vec<String> = if full {
            Vec::new()
        } else {
            let candidates: Vec<&str> = base_heads.values().filter_map(Value::as_str).collect();
            let held = holds_many(git_dir, &candidates);
            candidates
                .into_iter()
                .filter(|commit| held.contains(*commit))
                .map(str::to_string)
                .collect()
        };
        let unchanged = !full
            && base.is_some()
            && base_heads.len() == heads.len()
            && heads
                .iter()
                .all(|(n, c)| base_heads.get(n).and_then(Value::as_str) == Some(c.as_str()));
        if unchanged {
            repos_record.push(json!({"source": source, "file": Value::Null, "heads": heads, "refs": refs, "bytes": 0, "unchanged": true}));
            repos_manifest.push(
                json!({"source": source, "file": Value::Null, "heads": heads, "unchanged": true}),
            );
            continue;
        }
        let delta = repo_delta(&heads, &base_heads);
        if !full && !bundle_would_write(git_dir, &not)? {
            repos_record.push(json!({"source": source, "file": Value::Null, "heads": heads, "refs": refs, "bytes": 0, "unchanged": false, "delta": delta, "bundled": []}));
            repos_manifest.push(json!({"source": source, "file": Value::Null, "heads": heads, "unchanged": false, "delta": delta, "bundled": []}));
            continue;
        }
        let name = source_name(source, &mut taken, index);
        let file = scratch.join(format!("{name}.bundle"));
        git_bundle(git_dir, &file, &not)?;
        let bundled: Vec<Value> = if full {
            Vec::new()
        } else {
            bundle_refs(&file)?
                .into_iter()
                .map(|(commit, r)| json!({"commit": commit, "ref": r}))
                .collect()
        };
        let bytes = file_len(&file)?;
        let rel = format!("repos/{name}.bundle");
        fs::copy(&file, staging.join(&rel)).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut rec = json!({"source": source, "file": rel, "heads": heads, "refs": refs, "bytes": bytes, "unchanged": false});
        let mut man = json!({"source": source, "file": rel, "heads": heads, "unchanged": false});
        if !full {
            rec["delta"] = delta.clone();
            rec["bundled"] = json!(bundled);
            man["delta"] = delta;
            man["bundled"] = json!(bundled);
        }
        repos_record.push(rec);
        repos_manifest.push(man);
    }
    Ok((repos_record, repos_manifest, missing))
}

fn repo_delta(
    heads: &BTreeMap<String, String>,
    base_heads: &serde_json::Map<String, Value>,
) -> Value {
    json!({
        "added": heads.keys().filter(|n| !base_heads.contains_key(n.as_str())).cloned().collect::<Vec<_>>(),
        "moved": heads.iter().filter(|(n, c)| base_heads.get(n.as_str()).and_then(Value::as_str).is_some_and(|h| h != c.as_str())).map(|(n, _)| n.clone()).collect::<Vec<_>>(),
        "removed": base_heads.keys().filter(|n| !heads.contains_key(n.as_str())).cloned().collect::<Vec<_>>(),
    })
}

fn pack_and_encrypt_bundle(
    scratch: &Scratch,
    staging: &Path,
    manifest: &Value,
    seal: &Key,
) -> Result<(PathBuf, &'static str, u64, String, u64), String> {
    fs::write(
        staging.join("manifest.json"),
        serde_json::to_vec_pretty(manifest).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("manifest.json: {e}"))?;
    let tar = scratch.join("bundle.tar");
    let mut tar_cmd = Command::new("tar");
    tar_cmd.arg("-C").arg(staging).arg("-cf").arg(&tar).arg(".");
    run_ok(tar_cmd, "tar", "tar")?;
    let (compressed, extension) = compress_bundle(&scratch.join(""), &tar)?;
    let bytes = file_len(&compressed)?;
    let sha256 = sha256_file(&compressed)?;
    let encrypted = scratch.join("bundle.gpg");
    let stored_bytes = encrypt_and_verify(
        seal,
        &compressed,
        &encrypted,
        &scratch.join("bundle.back"),
        &sha256,
        "the encrypted bundle does not decrypt to the archive",
    )?;
    Ok((encrypted, extension, bytes, sha256, stored_bytes))
}

fn finish_bundle_output(
    settings: &Settings,
    sync: Option<&sync_dir::Part>,
    keys: &[String],
    (held, written): (u64, u64),
    (kind, bytes): (&str, u64),
    transcripts: &StagedTranscripts,
) {
    if let Some(local) = sync.and_then(|s| s.local.as_deref())
        && !keys.is_empty()
        && let Err(e) = sync_dir::write_local(&settings.root, local)
    {
        eprintln!("spawn backup bundle: the notes manifest's local copy: {e}");
    }
    if let Some(s) = sync {
        match s.record["refused"].as_str() {
            Some(r) => println!("spawn backup bundle: the notes folder was left out: {r}"),
            None => println!(
                "spawn backup bundle: the notes folder: {} files, {} taken ({} bytes)",
                s.record["files"], s.record["taken"], s.record["taken_bytes"]
            ),
        }
    }
    let (_, stored_list) = print_alert_and_keys(settings, held, written, keys);
    println!(
        "spawn backup bundle: {kind} {bytes} bytes for {} transcript files ({} bytes), {stored_list} stored",
        transcripts.entries.len(),
        transcripts.bytes
    );
}

fn upload_bundle(
    settings: &Settings,
    seal: &Key,
    tier: &str,
    now_ms: i64,
    (encrypted, extension, sha256, stored_bytes): (&Path, &str, &str, u64),
) -> Result<(u64, Vec<String>, Vec<Value>, u64), String> {
    let held = held_backup_bytes(settings)?;
    let key = settings.stored(&bundle_name(tier, now_ms, extension, &random_hex(4)?));
    let (mut keys, mut skipped, mut written) = (Vec::new(), Vec::new(), 0u64);
    if within_limit(held, written, stored_bytes, settings.limit_bytes) {
        put_object_with(
            settings,
            &key,
            encrypted,
            sha256,
            (0, &seal.name),
            &format!("max-time = \"{}\"\n", bundle_put_seconds(stored_bytes)),
        )?;
        written = written.saturating_add(stored_bytes);
        keys.push(key);
    } else {
        skipped.push(skip(tier, held, written, stored_bytes, settings));
    }
    Ok((held, keys, skipped, written))
}

fn bundle(flags: &Flags) -> Result<i32, String> {
    let started = Instant::now();
    let (settings, seal) = match load_sealing_settings(flags, "bundle") {
        Ok(pair) => pair,
        Err(code) => return Ok(code),
    };
    let _lock = Lock::acquire(&settings.root)?;
    let store = open_store()?;
    let now_ms = store.now_ms().map_err(|e| e.to_string())?;
    let earlier = sealed_alike(
        bundle_records(&store, &settings.prefix, now_ms)?,
        &seal.name,
    );
    let base = earlier.last();
    let full = full_bundle(Stamp::at(now_ms), &bundle_stamps(&earlier), now_ms);
    let sources = store
        .mission_sources()
        .map_err(|e| e.to_string())?
        .as_array()
        .cloned()
        .unwrap_or_default();
    let archive = settings.root.join(".transcripts");
    let window = window_files(&archive, now_ms, settings.transcript_days)?;
    let sync_dir = env_value("SPAWN_BACKUP_SYNC_DIR").filter(|d| !d.trim().is_empty());
    let scratch = if sync_dir.is_some() {
        sweep_bundle_scratch(&settings.root);
        Scratch::new_in(&settings.root, BUNDLE_SCRATCH)?
    } else {
        Scratch::new("backup-bundle")?
    };
    let staging = scratch.join("stage");
    for sub in ["repos", "transcripts"] {
        fs::create_dir_all(staging.join(sub)).map_err(|e| path_err(&staging, e))?;
    }
    let transcripts = stage_transcripts(&archive, &staging, &window, full, base)?;
    let (repos_record, repos_manifest, missing) =
        stage_repos(&store, &settings, &scratch, &staging, &sources, full, base)?;
    let sync = sync_dir.as_deref().map(|dir| {
        let scan = env_value("SPAWN_BACKUP_SYNC_SCAN")
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| sync_dir::DEFAULT_SCAN.to_string());
        sync_dir::take(&sync_dir::Run {
            dir: Path::new(dir),
            stage: &staging,
            full,
            base: base.map(|b| &b.record),
            root: &settings.root,
            scan: &scan,
        })
    });
    let (kind, tier) = if full {
        ("full", "full")
    } else {
        ("incremental", "incr")
    };
    let mut manifest = json!({
        "kind": kind, "base_event_id": base.map(|b| b.event_id),
        "transcripts": transcripts.entries, "repos": repos_manifest, "created_at_ms": now_ms,
    });
    if let Some(s) = &sync {
        manifest["sync"] = s.manifest.clone();
    }
    let (encrypted, ext, bytes, sha256, stored_bytes) =
        pack_and_encrypt_bundle(&scratch, &staging, &manifest, &seal)?;
    let (held, keys, skipped, written) = upload_bundle(
        &settings,
        &seal,
        tier,
        now_ms,
        (&encrypted, ext, &sha256, stored_bytes),
    )?;
    let over_alert = held.saturating_add(written) > settings.alert_bytes;
    let mut record = json!({
        "type": "backup.bundled", "sealed_with": seal.name, "kind": kind,
        "base_event_id": base.map(|b| b.event_id), "keys": keys, "tiers": [tier],
        "skipped": skipped, "sha256": sha256, "bytes": bytes, "stored_bytes": stored_bytes,
        "repos": repos_record, "missing": missing,
        "transcripts": { "files": transcripts.entries.len(), "bytes": transcripts.bytes, "sizes": transcripts.sizes, "sha256": transcripts.hashes },
        "held_bytes": held, "written_bytes": written, "alert_bytes": settings.alert_bytes,
        "limit_bytes": settings.limit_bytes, "over_alert": over_alert, "duration_ms": elapsed_ms(started),
    });
    if let Some(s) = &sync {
        record["sync"] = s.record.clone();
    }
    store
        .backup_record(&record)
        .map_err(|e| format!("backup.bundled: {e}"))?;
    finish_bundle_output(
        &settings,
        sync.as_ref(),
        &keys,
        (held, written),
        (kind, bytes),
        &transcripts,
    );
    Ok(0)
}

fn append_slice(source: &Path, target: &Path, offset: u64, size: u64) -> Result<(), String> {
    let mut file = File::open(source).map_err(|e| format!("{}: {e}", source.display()))?;
    let mut out = File::create(target).map_err(|e| format!("{}: {e}", target.display()))?;
    if offset > 0 {
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("{}: {e}", source.display()))?;
    }
    let mut left = size.saturating_sub(offset);
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
        let n = file
            .read(&mut buf[..want])
            .map_err(|e| format!("{}: {e}", source.display()))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("{}: {e}", target.display()))?;
        left -= n as u64;
    }
    Ok(())
}

fn append_not_args(cmd: &mut Command, not: &[String]) {
    if !not.is_empty() {
        cmd.arg("--not");
        cmd.args(not);
    }
}

fn git_bundle(source: &str, file: &Path, not: &[String]) -> Result<(), String> {
    let mut cmd = crate::sources::controller_git();
    cmd.args(["-C", source, "bundle", "create"])
        .arg(file)
        .args(["--branches", "--tags"]);
    append_not_args(&mut cmd, not);
    run_ok(
        cmd,
        "git bundle create",
        &format!("git bundle create {source}"),
    )?;
    Ok(())
}

fn bundle_refs(file: &Path) -> Result<Vec<(String, String)>, String> {
    let mut cmd = crate::sources::controller_git();
    cmd.args(["bundle", "list-heads"]).arg(file);
    let stdout = run_ok(
        cmd,
        "git bundle list-heads",
        &format!("git bundle list-heads {}", file.display()),
    )?;
    Ok(stdout
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, n)| *n != "HEAD")
        .map(|(c, n)| (c.to_string(), n.to_string()))
        .collect())
}

fn bundle_would_write(source: &str, not: &[String]) -> Result<bool, String> {
    let mut cmd = crate::sources::controller_git();
    cmd.args([
        "-C",
        source,
        "rev-list",
        "--objects",
        "--max-count=1",
        "--branches",
        "--tags",
    ]);
    append_not_args(&mut cmd, not);
    let stdout = run_ok(
        cmd,
        "git rev-list --objects",
        &format!("git rev-list --objects {source}"),
    )?;
    Ok(stdout.lines().next().is_some())
}

#[derive(Debug, Default, Clone)]
struct Drilled {
    database: Option<String>,
    events: Option<i64>,
    max_event_id: Option<i64>,
}

fn verify(flags: &Flags) -> Result<i32, String> {
    let started = Instant::now();
    let settings = match Settings::from_env(flags) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("spawn backup verify: {e}");
            record_verified(None, false, &e, &json!({}), &Drilled::default(), started);
            return Ok(config_exit_code(&e));
        }
    };
    let _lock = Lock::acquire(&settings.root)?;
    let store = open_store()?;
    let Some(drill_url) = settings.drill_url.clone() else {
        record_verified(
            Some(&store),
            false,
            "SPAWN_BACKUP_DRILL_DATABASE_URL is not set: the drill has no server to restore into",
            &json!({}),
            &Drilled::default(),
            started,
        );
        return Ok(2);
    };
    let now_ms = store.now_ms().map_err(|e| e.to_string())?;
    let dumps = dump_records(&store, &settings.prefix, now_ms)?;
    let Some(latest) = dumps.iter().rev().find(|e| {
        e.record["suspect"].is_null() && e.record["keys"].as_array().is_some_and(|k| !k.is_empty())
    }) else {
        record_verified(
            Some(&store),
            false,
            "no backup.dumped record with a key to verify",
            &json!({}),
            &Drilled::default(),
            started,
        );
        return Ok(2);
    };
    let key = latest.record["keys"][0]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let sealed_with = record_key("backup.dumped", latest.event_id, &latest.record);
    let (mut ok, mut reason, drilled) = match &sealed_with {
        Ok(name) => match restore_and_compare(&settings, &drill_url, latest, name) {
            Ok(d) => (true, String::new(), d),
            Err(RestoreError { reason, drilled }) => (false, reason, drilled),
        },
        Err(reason) => (false, reason.clone(), Drilled::default()),
    };
    let mut record = json!({
        "key": key,
        "sha256": latest.record["sha256"].as_str().unwrap_or_default(),
        "dumped_event_id": latest.event_id,
        "expected": {"events": latest.record["events"], "max_event_id": latest.record["max_event_id"]},
        "events": drilled.events,
        "max_event_id": drilled.max_event_id,
        "server": parse_pg_url(&drill_url).map(|u| u.server()).unwrap_or_default(),
    });
    if let Ok(name) = &sealed_with {
        record["sealed_with"] = json!(name);
    }
    if ok {
        match verify_bundle(&settings, &store, now_ms) {
            Ok(check) => record["bundle"] = check,
            Err(e) => {
                record["bundle"] = json!({"checked": true, "ok": false, "reason": e});
                ok = false;
                reason = e;
            }
        }
    }
    record_verified(Some(&store), ok, &reason, &record, &drilled, started);
    if ok {
        let bundle_msg = match record["bundle"]["checked"].as_bool() {
            Some(true) => format!(
                "the bundle {} opens ({} repos, {} transcript files)",
                record["bundle"]["key"].as_str().unwrap_or_default(),
                record["bundle"]["repos"].as_i64().unwrap_or_default(),
                record["bundle"]["transcripts"]["files"]
                    .as_i64()
                    .unwrap_or_default()
            ),
            _ => "no bundle to open yet".to_string(),
        };
        println!(
            "spawn backup verify: {key} restored to its record ({} events, max id {}) into {}; {bundle_msg}",
            record["events"],
            record["max_event_id"],
            drilled.database.as_deref().unwrap_or("a scratch database"),
        );
        Ok(0)
    } else {
        eprintln!("spawn backup verify: {reason}");
        Ok(1)
    }
}

fn fetch_and_decrypt_verified(
    settings: &Settings,
    key: &str,
    expected_sha: &str,
    sealed_with: &str,
    kind_label: &str,
    scratch: &Scratch,
    out_raw: &Path,
) -> Result<(), String> {
    let Some((bytes, headers)) = get_object_bytes(settings, key)? else {
        return Err(if kind_label == "bundle" {
            format!("the bucket does not hold the bundle {key}")
        } else {
            format!("the bucket does not hold {key}")
        });
    };
    if let Some(meta) = header_value(&headers, "x-amz-meta-sha256")
        && meta != expected_sha
    {
        let subj = if kind_label == "bundle" {
            "the bundle's"
        } else {
            "the object's"
        };
        return Err(format!(
            "{subj} x-amz-meta-sha256 {meta} is not the record's {expected_sha}"
        ));
    }
    same_key(sealed_with, &object_key(key, &headers)?)?;
    let seal = reading_key(sealed_with, &format!("the {kind_label}"))?;
    let encrypted = scratch.join(format!("{kind_label}.gpg"));
    fs::write(&encrypted, &bytes).map_err(|e| format!("{}: {e}", encrypted.display()))?;
    decrypt_with(&seal, &encrypted, out_raw).map_err(|e| {
        if kind_label == "bundle" {
            e
        } else {
            format!("the object does not decrypt: {e}")
        }
    })?;
    let found = sha256_file(out_raw)?;
    if found != expected_sha {
        return Err(format!(
            "the {kind_label}'s sha256 {found} is not the record's {expected_sha}"
        ));
    }
    Ok(())
}

fn verify_bundle(settings: &Settings, store: &PostgresStore, now_ms: i64) -> Result<Value, String> {
    let earlier = bundle_records(store, &settings.prefix, now_ms)?;
    let Some(latest) = earlier
        .iter()
        .rev()
        .find(|e| e.record["keys"].as_array().is_some_and(|k| !k.is_empty()))
    else {
        return Ok(json!({"checked": false, "reason": "no backup.bundled record with a key"}));
    };
    let key = latest.record["keys"][0].as_str().unwrap_or_default();
    let expected_sha = latest.record["sha256"].as_str().unwrap_or_default();
    let kind = latest.record["kind"].as_str().unwrap_or_default();
    let sealed_with = record_key("backup.bundled", latest.event_id, &latest.record)?;

    let scratch = Scratch::new("verify-bundle")?;
    let raw = scratch.join("bundle.raw");
    fetch_and_decrypt_verified(
        settings,
        key,
        expected_sha,
        &sealed_with,
        "bundle",
        &scratch,
        &raw,
    )?;
    let (tar, compression) = decompress_bundle(&scratch.join(""), &raw)?;
    let unpacked = scratch.join("unpacked");
    fs::create_dir_all(&unpacked).map_err(|e| format!("{}: {e}", unpacked.display()))?;
    let mut tar_cmd = Command::new("tar");
    tar_cmd.arg("-xf").arg(&tar).arg("-C").arg(&unpacked);
    run_ok(
        tar_cmd,
        "tar -xf",
        &format!("the bundle {key} is no tar archive ({compression})"),
    )?;
    let manifest_bytes = fs::read(unpacked.join("manifest.json"))
        .map_err(|e| format!("the bundle {key} holds no manifest.json ({compression}): {e}"))?;
    let manifest: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| format!("the bundle's manifest.json: {e}"))?;
    let manifest_kind = manifest["kind"].as_str().unwrap_or_default();
    if manifest_kind != kind {
        return Err(format!(
            "the bundle's manifest says {manifest_kind:?}; its record says {kind:?}"
        ));
    }

    let (mut files, mut held) = (0i64, 0u64);
    for entry in manifest["transcripts"].as_array().into_iter().flatten() {
        let path = entry["path"].as_str().unwrap_or_default();
        let want = entry["bytes"].as_u64().unwrap_or(0);
        let size = fs::metadata(unpacked.join("transcripts").join(path))
            .map_err(|_| format!("the bundle holds no transcripts/{path}"))?
            .len();
        if size != want {
            return Err(format!(
                "the bundle's transcripts/{path} is {size} bytes; its manifest says {want}"
            ));
        }
        files += 1;
        held = held.saturating_add(size);
    }
    let want_files = latest.record["transcripts"]["files"].as_i64().unwrap_or(-1);
    let want_bytes = latest.record["transcripts"]["bytes"].as_u64().unwrap_or(0);
    if files != want_files || held != want_bytes {
        return Err(format!(
            "the bundle holds {files} transcript files ({held} bytes); its record says {want_files} ({want_bytes})"
        ));
    }
    let (repos, alone) = verify_bundle_repos(&scratch, &unpacked, &manifest, key, kind)?;
    Ok(json!({
        "checked": true, "ok": true, "key": key, "sealed_with": sealed_with,
        "bundled_event_id": latest.event_id, "kind": kind, "sha256": expected_sha,
        "compression": compression, "repos": repos, "verified_alone": alone,
        "transcripts": {"files": files, "bytes": held},
    }))
}

fn fmt_ref_pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(c, n)| format!("{n} at {c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn verify_one_bundle_repo(
    unpacked: &Path,
    empty: &Path,
    repo: &Value,
    key: &str,
    kind: &str,
) -> Result<Option<String>, String> {
    let Some(file) = repo["file"].as_str() else {
        return Ok(None);
    };
    let source = repo["source"].as_str().unwrap_or_default();
    let named: Vec<(String, String)> = repo["heads"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(n, c)| (c.as_str().unwrap_or_default().to_string(), n.clone()))
        .collect();
    let bundle_path = unpacked.join(file);
    let listed: BTreeSet<(String, String)> = bundle_refs(&bundle_path)
        .map_err(|e| {
            let msg = e.split_once(": ").map_or(e.as_str(), |(_, m)| m);
            format!("{source}'s bundle in {key} does not open: {msg}")
        })?
        .into_iter()
        .collect();
    let unknown: Vec<_> = listed
        .iter()
        .filter(|p| !named.contains(*p))
        .cloned()
        .collect();
    ensure_ok(unknown.is_empty(), || {
        format!(
            "{source}'s bundle in {key} lists {} the manifest does not name",
            fmt_ref_pairs(&unknown)
        )
    })?;
    let required: Vec<(String, String)> = if kind == "full" {
        named
    } else {
        let req: Vec<_> = repo["bundled"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some((
                    e["commit"].as_str()?.to_string(),
                    e["ref"].as_str()?.to_string(),
                ))
            })
            .collect();
        let bad: Vec<_> = req
            .iter()
            .filter(|p| !named.contains(*p))
            .cloned()
            .collect();
        ensure_ok(bad.is_empty(), || {
            format!(
                "{source}'s manifest records as bundled {} not among its heads",
                fmt_ref_pairs(&bad)
            )
        })?;
        ensure_ok(!req.is_empty(), || {
            format!("{source}'s bundle in {key} is an increment that holds no ref")
        })?;
        req
    };
    let missing: Vec<_> = required
        .iter()
        .filter(|p| !listed.contains(*p))
        .cloned()
        .collect();
    ensure_ok(
        missing.is_empty() && !(listed.is_empty() && kind != "full"),
        || {
            let detail = if missing.is_empty() {
                "any head (an empty bundle)".to_string()
            } else {
                fmt_ref_pairs(&missing)
            };
            format!("{source}'s bundle in {key} does not list {detail}")
        },
    )?;
    if kind == "full" {
        let mut vcmd = crate::sources::controller_git();
        vcmd.arg("--git-dir")
            .arg(empty)
            .args(["bundle", "verify", "-q"])
            .arg(&bundle_path);
        run_ok(
            vcmd,
            "git bundle verify",
            &format!("{source}'s full bundle in {key} does not verify alone"),
        )?;
        return Ok(Some(source.to_string()));
    }
    Ok(Some(String::new()))
}

fn verify_bundle_repos(
    scratch: &Scratch,
    unpacked: &Path,
    manifest: &Value,
    key: &str,
    kind: &str,
) -> Result<(i64, Vec<String>), String> {
    let empty = scratch.join("empty.git");
    if kind == "full" {
        let mut cmd = crate::sources::controller_git();
        cmd.args(["init", "-q", "--bare"]).arg(&empty);
        run_ok(cmd, "git init --bare", "git init --bare")?;
    }
    let (mut repos, mut alone) = (0i64, Vec::new());
    for repo in manifest["repos"].as_array().into_iter().flatten() {
        if let Some(src) = verify_one_bundle_repo(unpacked, &empty, repo, key, kind)? {
            repos += 1;
            if !src.is_empty() {
                alone.push(src);
            }
        }
    }
    Ok((repos, alone))
}

struct RestoreError {
    reason: String,
    drilled: Drilled,
}

fn restore_and_compare(
    settings: &Settings,
    drill_url: &str,
    latest: &DumpRecord,
    sealed_with: &str,
) -> Result<Drilled, RestoreError> {
    let mut drilled = Drilled::default();
    let fail = |reason: String, drilled: Drilled| RestoreError { reason, drilled };
    let key = latest.record["keys"][0].as_str().unwrap_or_default();
    let expected_sha = latest.record["sha256"].as_str().unwrap_or_default();
    let scratch = Scratch::new("drill").map_err(|e| fail(e, drilled.clone()))?;
    let raw = scratch.join("dump");
    fetch_and_decrypt_verified(
        settings,
        key,
        expected_sha,
        sealed_with,
        "dump",
        &scratch,
        &raw,
    )
    .map_err(|e| fail(e, drilled.clone()))?;
    let url = parse_pg_url(drill_url).map_err(|e| fail(e, drilled.clone()))?;
    let base = if url.database.is_empty() {
        "postgres"
    } else {
        &url.database
    };
    let database = format!(
        "spawn_drill_{}_{}",
        spawn_unix_seconds(),
        random_hex(4).unwrap_or_default()
    );
    create_database(settings, &url, base, &database).map_err(|e| fail(e, drilled.clone()))?;
    drilled.database = Some(database.clone());
    let outcome = restore_into(settings, &url, base, &database, &raw, &scratch).and_then(|res| {
        verify_restored_events(drill_url, &database)?;
        Ok(res)
    });
    let dropped = drop_database(settings, &url, base, &database);
    match outcome {
        Ok((events, max_event_id)) => {
            drilled.events = Some(events);
            drilled.max_event_id = Some(max_event_id);
            let want_events = latest.record["events"].as_i64().unwrap_or(-1);
            let want_max = latest.record["max_event_id"].as_i64().unwrap_or(-1);
            if events != want_events || max_event_id != want_max {
                return Err(fail(
                    format!(
                        "the restore holds {events} events (max id {max_event_id}); its record says {want_events} (max id {want_max})"
                    ),
                    drilled,
                ));
            }
            if let Err(e) = dropped {
                return Err(fail(
                    format!("the scratch database {database} could not be dropped: {e}"),
                    drilled,
                ));
            }
            Ok(drilled)
        }
        Err(e) => Err(fail(
            match dropped {
                Ok(()) => e,
                Err(d) => format!("{e}; and {d}"),
            },
            drilled,
        )),
    }
}

fn get_object_bytes(settings: &Settings, key: &str) -> Result<Option<(Vec<u8>, String)>, String> {
    get_object_with(settings, key, get_pause_secs)
}

fn get_object_with(
    settings: &Settings,
    key: &str,
    pause: fn(u32) -> u64,
) -> Result<Option<(Vec<u8>, String)>, String> {
    let scratch = Scratch::new("get")?;
    let body = scratch.join("body");
    let headers_file = scratch.join("headers");
    let Some(headers) = download_object(settings, key, pause, &body, &headers_file)? else {
        return Ok(None);
    };
    let bytes = fs::read(&body).map_err(|e| format!("{}: {e}", body.display()))?;
    Ok(Some((bytes, headers)))
}

/// Download an object directly into `dest` and return its final response
/// headers. The resumable scratch files are created next to `dest` so the
/// completed body is a same-filesystem rename: callers that only decrypt the
/// file afterwards never hold the whole object in the process heap.
pub(super) fn get_object_to_file(
    settings: &Settings,
    key: &str,
    dest: &Path,
) -> Result<Option<String>, String> {
    let parent = dest
        .parent()
        .ok_or_else(|| format!("{}: has no parent directory", dest.display()))?;
    let scratch = Scratch::new_in(parent, "get")?;
    let body = scratch.join("body");
    let headers_file = scratch.join("headers");
    let Some(headers) = download_object(settings, key, get_pause_secs, &body, &headers_file)?
    else {
        return Ok(None);
    };
    fs::rename(&body, dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(Some(headers))
}

/// Run the resumable GET loop into `body` and `headers_file`, verify the
/// content length and any plain-MD5 ETag, and return the final headers.
/// `Ok(None)` means the bucket answered 404.
fn download_object(
    settings: &Settings,
    key: &str,
    pause: fn(u32) -> u64,
    body: &Path,
    headers_file: &Path,
) -> Result<Option<String>, String> {
    let size = |p: &Path| fs::metadata(p).map_or(0, |m| m.len());
    let (mut total, mut headers, mut errors, mut joined) =
        (None::<u64>, String::new(), Vec::new(), false);
    for attempt in 0..GET_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(pause(attempt)));
        }
        let have = size(body);
        if total == Some(have) {
            break;
        }
        joined |= have > 0;
        let options = get_options(have, total.map(|t| t.saturating_sub(have)));
        let etag = header_value(&headers, "etag").filter(|_| have > 0);
        let if_match: Vec<(&str, &str)> = etag.iter().map(|e| ("If-Match", e.as_str())).collect();
        let _ = fs::remove_file(headers_file);
        let get = Req {
            headers: &if_match,
            options: &options,
            ..Req::new("GET", key)
        };
        let result = run_curl(settings, &get, body, headers_file);
        let these = fs::read_to_string(headers_file).unwrap_or_default();
        let status = result
            .as_ref()
            .ok()
            .copied()
            .or_else(|| last_status(&these));
        match status {
            Some(s @ (200 | 206)) => {
                if let Some(len) = object_length(s, &these) {
                    total = Some(len);
                }
                headers = these;
            }
            Some(416) => {
                if let Some(len) = unsatisfiable_length(&these) {
                    total = Some(len);
                }
            }
            _ => {}
        }
        match result {
            Ok(200 | 206) => {}
            Ok(404) => return Ok(None),
            Ok(416) if total == Some(have) => break,
            Ok(412) => {
                return Err(format!(
                    "GET {key}: the object changed between attempts (If-Match answered 412)"
                ));
            }
            Ok(s) => return Err(format!("GET {key} answered {s}")),
            Err(e) => {
                if e.contains("exit 33:") {
                    let _ = fs::remove_file(body);
                }
                errors.push(format!("attempt {}: {e}", attempt + 1));
            }
        }
        if total == Some(size(body)) {
            break;
        }
    }
    let have = size(body);
    let Some(total) = total.filter(|&t| t == have) else {
        return Err(format!(
            "GET {key}: {have} of {} bytes after {GET_ATTEMPTS} attempts ({})",
            total.map_or_else(|| "an unknown number of".to_string(), |t| t.to_string()),
            errors.join("; ")
        ));
    };
    let etag = header_value(&headers, "etag")
        .unwrap_or_default()
        .trim_matches('"')
        .to_ascii_lowercase();
    if joined && is_plain_md5(&etag) {
        let found = md5_file(body)?;
        if found != etag {
            return Err(format!(
                "GET {key}: the {total} bytes have MD5 {found}, not the ETag {etag}"
            ));
        }
    }
    Ok(Some(headers))
}

pub(crate) fn get_options(have: u64, remaining: Option<u64>) -> String {
    let cap = 600 + remaining.unwrap_or(256 * 1024 * 1024) / GET_FLOOR_BYTES_PER_SEC;
    let mut options = format!(
        "max-time = \"{cap}\"\nspeed-limit = \"{GET_STALL_BYTES}\"\nspeed-time = \"{GET_STALL_SECS}\"\n"
    );
    if have > 0 {
        let _ = writeln!(options, "continue-at = \"{have}\"");
    }
    options
}

pub(crate) fn get_pause_secs(attempt: u32) -> u64 {
    [0, 5, 15, 30, 60, 120][usize::try_from(attempt).unwrap_or(5).min(5)]
}

pub(crate) fn object_length(status: u16, headers: &str) -> Option<u64> {
    match status {
        206 => header_value(headers, "content-range")
            .and_then(|r| r.rsplit_once('/').map(|(_, t)| t.trim().to_string()))
            .and_then(|t| t.parse().ok()),
        200 => header_value(headers, "content-length").and_then(|t| t.parse().ok()),
        _ => None,
    }
}

pub(crate) fn is_plain_md5(etag: &str) -> bool {
    etag.len() == 32 && etag.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn last_status(headers: &str) -> Option<u16> {
    headers
        .lines()
        .rev()
        .find(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
}

pub(crate) fn unsatisfiable_length(headers: &str) -> Option<u64> {
    header_value(headers, "content-range")
        .and_then(|r| r.strip_prefix("bytes */").map(|t| t.trim().to_string()))
        .and_then(|t| t.parse().ok())
}

fn spawn_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

fn psql(
    settings: &Settings,
    url: &PgUrl,
    database: &str,
    sql: Option<&str>,
    file: Option<&Path>,
) -> Result<(bool, String, String), String> {
    if sql.is_none() && file.is_none() {
        return Err(
            "psql: refusing to run with neither sql nor file (would read stdin and exit 0 doing nothing)"
                .to_string(),
        );
    }
    // Callers pass either `sql` or `file`, never both; if both were ever passed,
    // psql would receive both `-c` and `-f`.
    let mut cmd = Command::new(settings.pg_tool("psql"));
    cmd.args(["-X", "-q", "-tA", "-d", database]);
    if file.is_some() {
        cmd.args(["-v", "ON_ERROR_STOP=1", "--single-transaction"]);
    }
    if let Some(sql) = sql {
        cmd.args(["-v", "ON_ERROR_STOP=1", "-c", sql]);
    }
    if let Some(file) = file {
        cmd.arg("-f").arg(file);
    }
    cmd.envs(url.env());
    output(cmd, "psql")
}

fn psql_ok(
    settings: &Settings,
    url: &PgUrl,
    database: &str,
    sql: Option<&str>,
    file: Option<&Path>,
    err_prefix: &str,
) -> Result<String, String> {
    let (ok, stdout, stderr) = psql(settings, url, database, sql, file)?;
    if ok {
        Ok(stdout)
    } else {
        Err(format!("{err_prefix}: {}", stderr.trim()))
    }
}

fn create_database(
    settings: &Settings,
    url: &PgUrl,
    base: &str,
    database: &str,
) -> Result<(), String> {
    if !database
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(format!(
            "the scratch database name {database:?} is not a plain identifier"
        ));
    }
    let found = psql_ok(
        settings,
        url,
        base,
        Some(&format!(
            "select 1 from pg_database where datname = '{database}'"
        )),
        None,
        "the drill server",
    )?;
    if !found.trim().is_empty() {
        return Err(format!(
            "the database {database} already exists: the drill makes its own"
        ));
    }
    psql_ok(
        settings,
        url,
        base,
        Some(&format!("create database \"{database}\"")),
        None,
        &format!("create database {database}"),
    )?;
    Ok(())
}

fn drop_database(
    settings: &Settings,
    url: &PgUrl,
    base: &str,
    database: &str,
) -> Result<(), String> {
    psql_ok(
        settings,
        url,
        base,
        Some(&format!(
            "drop database if exists \"{database}\" with (force)"
        )),
        None,
        &format!("drop database {database}"),
    )?;
    Ok(())
}

pub(crate) fn server_major(version: &str) -> u32 {
    version
        .trim()
        .split(['.', ' '])
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0)
}

enum RestoreLine<'a> {
    Keep(&'a str),
    Replace(String),
    Drop,
}

fn contains_ascii_ci(haystack: &str, needle: &[u8]) -> bool {
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn eat_keyword_ci(bytes: &[u8], i: usize, kw: &[u8]) -> Option<usize> {
    let i = skip_ws(bytes, i);
    let end = i.checked_add(kw.len())?;
    if !bytes.get(i..end)?.eq_ignore_ascii_case(kw) {
        return None;
    }
    if bytes
        .get(end)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return None;
    }
    Some(end)
}

fn eat_ident(bytes: &[u8], i: usize) -> Option<usize> {
    let mut i = skip_ws(bytes, i);
    if bytes.get(i) == Some(&b'"') {
        i += 1;
        while let Some(&b) = bytes.get(i) {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                } else {
                    return Some(i + 1);
                }
            } else {
                i += 1;
            }
        }
        return None;
    }
    let start = i;
    while bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || !b.is_ascii())
    {
        i += 1;
    }
    (i > start).then_some(i)
}

fn eat_table_name(bytes: &[u8], i: usize) -> Option<usize> {
    let mut end = eat_ident(bytes, i)?;
    let mut next = skip_ws(bytes, end);
    while bytes.get(next) == Some(&b'.') {
        end = eat_ident(bytes, next + 1)?;
        next = skip_ws(bytes, end);
    }
    Some(end)
}

fn split_options(opts: &str) -> Option<Vec<&str>> {
    let bytes = opts.as_bytes();
    let mut parts = Vec::new();
    let (mut start, mut i) = (0, 0);
    let mut quote: Option<u8> = None;
    while let Some(&b) = bytes.get(i) {
        match quote {
            Some(q) if b == q => {
                if bytes.get(i + 1) == Some(&q) {
                    i += 2;
                    continue;
                }
                quote = None;
            }
            None if matches!(b, b'\'' | b'"') => quote = Some(b),
            None if b == b',' => {
                parts.push(&opts[start..i]);
                start = i + 1;
            }
            Some(_) | None => {}
        }
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    parts.push(&opts[start..]);
    Some(parts)
}

fn is_copy_from_stdin(line: &str) -> bool {
    let Some(rest) = line.trim().strip_suffix(';') else {
        return false;
    };
    let rest = rest.trim_end().as_bytes();
    eat_keyword_ci(rest, 0, b"COPY").is_some()
        && rest.len() > 10
        && rest[rest.len() - 10..].eq_ignore_ascii_case(b"FROM stdin")
        && rest[rest.len() - 11].is_ascii_whitespace()
}

fn strip_pg_attver_line(line: &str) -> RestoreLine<'_> {
    if !contains_ascii_ci(line, b"pg_attver") {
        return RestoreLine::Keep(line);
    }
    let trimmed = line.trim_end();
    let bytes = trimmed.as_bytes();
    let Some(after_alter_kw) = eat_keyword_ci(bytes, 0, b"ALTER") else {
        return RestoreLine::Keep(line);
    };
    let Some(after_table_kw) = eat_keyword_ci(bytes, after_alter_kw, b"TABLE") else {
        return RestoreLine::Keep(line);
    };
    let after_only = eat_keyword_ci(bytes, after_table_kw, b"ONLY").unwrap_or(after_table_kw);
    let Some(after_table) = eat_table_name(bytes, after_only) else {
        return RestoreLine::Keep(line);
    };
    let Some(after_alter) = eat_keyword_ci(bytes, after_table, b"ALTER") else {
        return RestoreLine::Keep(line);
    };
    let Some(after_col_kw) = eat_keyword_ci(bytes, after_alter, b"COLUMN") else {
        return RestoreLine::Keep(line);
    };
    let Some(after_col) = eat_ident(bytes, after_col_kw) else {
        return RestoreLine::Keep(line);
    };
    let Some(after_set) = eat_keyword_ci(bytes, after_col, b"SET") else {
        return RestoreLine::Keep(line);
    };
    let open = skip_ws(bytes, after_set);
    if bytes.get(open) != Some(&b'(') {
        return RestoreLine::Keep(line);
    }
    let Some(rest) = trimmed.strip_suffix(';') else {
        return RestoreLine::Keep(line);
    };
    let Some(close) = rest.trim_end().len().checked_sub(1) else {
        return RestoreLine::Keep(line);
    };
    if bytes.get(close) != Some(&b')') || close <= open {
        return RestoreLine::Keep(line);
    }
    let Some(opts) = split_options(&trimmed[open + 1..close]) else {
        return RestoreLine::Keep(line);
    };
    let mut kept = Vec::with_capacity(opts.len());
    let mut stripped = false;
    for opt in opts {
        let opt = opt.trim();
        let is_pg_attver = opt.split_once('=').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("pg_attver") && !v.trim().is_empty()
        });
        if is_pg_attver {
            stripped = true;
        } else if !opt.is_empty() {
            kept.push(opt);
        }
    }
    if !stripped {
        return RestoreLine::Keep(line);
    }
    if kept.is_empty() {
        RestoreLine::Drop
    } else {
        RestoreLine::Replace(format!(
            "{}{}{}",
            &trimmed[..=open],
            kept.join(", "),
            &trimmed[close..]
        ))
    }
}

pub(crate) fn without_transaction_timeout(sql: &str, major: u32) -> String {
    if major >= 18 {
        return sql.to_string();
    }
    let drop_transaction_timeout = major < 17;
    let mut in_copy = false;
    let mut kept = String::with_capacity(sql.len());
    for line in sql.lines() {
        if in_copy {
            if line == "\\." {
                in_copy = false;
            }
            let _ = writeln!(kept, "{line}");
            continue;
        }
        if is_copy_from_stdin(line) {
            in_copy = true;
            let _ = writeln!(kept, "{line}");
            continue;
        }
        if drop_transaction_timeout && line.trim() == "SET transaction_timeout = 0;" {
            continue;
        }
        match strip_pg_attver_line(line) {
            RestoreLine::Keep(original) => {
                let _ = writeln!(kept, "{original}");
            }
            RestoreLine::Replace(rewritten) => {
                let _ = writeln!(kept, "{rewritten}");
            }
            RestoreLine::Drop => {}
        }
    }
    kept
}

pub(crate) fn restore_script_path<'a>(script: &'a Path, filtered: Option<&'a Path>) -> &'a Path {
    filtered.unwrap_or(script)
}

fn restore_into(
    settings: &Settings,
    url: &PgUrl,
    base: &str,
    database: &str,
    dump: &Path,
    scratch: &Scratch,
) -> Result<(i64, i64), String> {
    let version = psql_ok(
        settings,
        url,
        base,
        Some("show server_version"),
        None,
        "the drill server",
    )?;
    let script = scratch.join("restore.sql");
    let mut cmd = Command::new(settings.pg_tool("pg_restore"));
    cmd.args(["--no-owner", "--no-acl", "-f"])
        .arg(&script)
        .arg(dump);
    run_ok(cmd, "pg_restore", "pg_restore")?;
    let major = server_major(&version);
    // PG >= 18 understands both `SET transaction_timeout` and `pg_attver`, so feed the dump
    // straight to psql instead of loading it twice through in-memory Strings for a no-op rewrite.
    let filtered = if major >= 18 {
        None
    } else {
        let sql = fs::read_to_string(&script).map_err(|e| format!("{}: {e}", script.display()))?;
        let filtered = scratch.join("restore.filtered.sql");
        fs::write(&filtered, without_transaction_timeout(&sql, major))
            .map_err(|e| format!("{}: {e}", filtered.display()))?;
        Some(filtered)
    };
    psql_ok(
        settings,
        url,
        database,
        None,
        Some(restore_script_path(&script, filtered.as_deref())),
        "the restore failed",
    )?;
    let counts = psql_ok(
        settings,
        url,
        database,
        Some("select count(*) || ' ' || coalesce(max(id), 0) from spawn_events"),
        None,
        "the restored database",
    )?;
    let mut parts = counts.split_whitespace();
    Ok((
        parts.next().and_then(|p| p.parse().ok()).unwrap_or(-1),
        parts.next().and_then(|p| p.parse().ok()).unwrap_or(-1),
    ))
}

fn record_verified(
    store: Option<&PostgresStore>,
    ok: bool,
    reason: &str,
    naming: &Value,
    drilled: &Drilled,
    started: Instant,
) {
    let Some(store) = store else { return };
    let field = |k: &str| naming.get(k).cloned().unwrap_or(Value::Null);
    let mut record = json!({
        "type": "backup.verified", "ok": ok, "reason": reason,
        "key": field("key"), "sha256": field("sha256"), "dumped_event_id": field("dumped_event_id"),
        "sealed_with": field("sealed_with"), "expected": field("expected"),
        "events": drilled.events, "max_event_id": drilled.max_event_id,
        "database": drilled.database, "server": field("server"), "bundle": field("bundle"),
        "duration_ms": elapsed_ms(started),
    });
    if record["server"].is_null()
        && let Ok(Some(drilled_url)) = drill_database_url()
        && let Ok(url) = parse_pg_url(&drilled_url)
    {
        record["server"] = json!(url.server());
    }
    let _ = store.backup_record(&record);
}

pub(crate) fn url_for_database(drill_url: &str, database: &str) -> Result<String, String> {
    let (scheme, rest) = drill_url
        .split_once("://")
        .filter(|(s, _)| *s == "postgres" || *s == "postgresql")
        .ok_or_else(|| "the drill database URL is not a postgres:// URL".to_string())?;
    let (head, query) = rest.split_once('?').unwrap_or((rest, ""));
    let authority = head.split_once('/').map_or(head, |(a, _)| a);
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("dbname="))
        .collect();
    if kept.is_empty() {
        Ok(format!("{scheme}://{authority}/{database}"))
    } else {
        Ok(format!(
            "{scheme}://{authority}/{database}?{}",
            kept.join("&")
        ))
    }
}

pub(crate) fn verify_restored_events(drill_url: &str, database: &str) -> Result<usize, String> {
    let url = url_for_database(drill_url, database)?;
    let store = PostgresStore::connect_with_options(&url, &crate::config::pg_connect_options(None))
        .map_err(|e| format!("connect restored database {database}: {e}"))?;
    verify_store_events(&store, 1000)
}

pub(crate) fn verify_store_events(
    store: &dyn spawn_core::port::EventLog,
    batch_size: usize,
) -> Result<usize, String> {
    use spawn_core::event::GlobalPosition;
    let (mut after, mut decoded) = (GlobalPosition(0), 0usize);
    loop {
        let batch = store
            .read_global(after, batch_size)
            .map_err(|e| format!("decode restored spawn_events: {e}"))?;
        decoded += batch.len();
        let Some(last) = (batch.len() >= batch_size).then(|| batch.last()).flatten() else {
            return Ok(decoded);
        };
        if last.position <= after {
            return Err("decode restored spawn_events: cursor did not advance".to_string());
        }
        after = last.position;
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{
        R2, Settings, Stamp, Tier, bundle_compression, bundle_stamps, copy_events, full_bundle,
        get_object_to_file, get_options, get_pause_secs, is_plain_md5, md5_hex, not_locked_forever,
        object_length, parse_env_file, parse_listing, parse_listing_tagged, parse_pg_url, psql,
        put_object, random_hex, read_bundle_records, read_dump_records, restore_script_path,
        server_major, suspect, tiers_for, transcript_offset, window_files, within_limit,
        without_transaction_timeout,
    };
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    const MADE_UP_SECRET: &str = "bb-made-up-passphrase-0123456789";

    fn stamp(text: &str) -> Stamp {
        Stamp::parse(text).expect("a stamp")
    }

    fn write_mode(path: &Path, body: &str, mode: u32) {
        if path.exists() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn config_headers(cfg: &str) -> Vec<(String, String)> {
        cfg.lines()
            .filter_map(|l| {
                l.strip_prefix("header = \"")?
                    .strip_suffix('"')?
                    .split_once(':')
            })
            .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect()
    }

    fn made_up_r2_settings(seal: Option<&str>) -> Settings {
        Settings {
            root: "/made-up".into(),
            key_file: "/made-up/backup.key.k1".into(),
            seal: seal.map_or_else(
                || Err("no sealing key in this test".into()),
                |name| {
                    Ok(super::Key {
                        name: name.into(),
                        file: format!("/made-up/backup.key.{name}").into(),
                    })
                },
            ),
            r2: R2 {
                endpoint: "https://made-up.r2.example".into(),
                bucket: "made-up-store".into(),
                access_key: "made-up-access-id-136".into(),
                secret_key: MADE_UP_SECRET.into(),
            },
            pg_bin: None,
            compress: "zstd:9".into(),
            transcript_days: 14,
            limit_bytes: 1,
            alert_bytes: 1,
            prefix: String::new(),
            drill_url: None,
        }
    }

    #[test]
    fn prefix_url_md5_env_tiers_and_scheduling_contract() {
        for (inp, exp) in [
            (None, ""),
            (Some(""), ""),
            (Some("  "), ""),
            (Some("locktest/"), "locktest/"),
        ] {
            assert_eq!(super::prefix_value(inp.map(str::to_string)), Ok(exp.into()));
        }
        for bad in [
            "locktest",
            "/locktest/",
            "a//b/",
            "../x/",
            "a/../b/",
            "s3://x/",
            "a b/",
        ] {
            assert!(super::prefix_value(Some(bad.into())).is_err(), "{bad:?}");
        }
        assert_eq!(
            super::url_for_database(
                "postgres://spawn:secret@127.0.0.1:65432/postgres?sslmode=disable&dbname=old",
                "spawn_drill_42"
            )
            .unwrap(),
            "postgres://spawn:secret@127.0.0.1:65432/spawn_drill_42?sslmode=disable"
        );
        assert_eq!(
            super::url_for_database("postgresql://127.0.0.1:65432", "spawn_drill_42").unwrap(),
            "postgresql://127.0.0.1:65432/spawn_drill_42"
        );
        assert!(
            !super::url_for_database("https://secret_pass@example.com/db", "x")
                .unwrap_err()
                .contains("secret_pass")
        );
        let url =
            parse_pg_url("postgres://u:p%40ss@db.example:6543/spawn?sslmode=disable").unwrap();
        assert_eq!(
            (
                url.user.as_str(),
                url.password.as_str(),
                url.server().as_str(),
                url.database.as_str()
            ),
            ("u", "p@ss", "db.example:6543", "spawn")
        );
        let sock = parse_pg_url("postgres://u@%2Frun%2Fpostgresql/x").unwrap();
        assert_eq!(
            (
                sock.host.as_str(),
                sock.port.as_str(),
                sock.server().as_str()
            ),
            ("/run/postgresql", "5432", "/run/postgresql")
        );
        for (raw, h, p) in [
            ("postgres://u@[::1]:5433/x", "::1", "5433"),
            ("postgres://u@a/b?host=/tmp&port=5555", "/tmp", "5555"),
        ] {
            let parsed = parse_pg_url(raw).unwrap();
            assert_eq!((parsed.host.as_str(), parsed.port.as_str()), (h, p));
        }
        assert!(parse_pg_url("mysql://x").is_err() && parse_pg_url("postgres://a,b/x").is_err());
    }

    #[test]
    fn md5_env_compression_and_pg_version_contract() {
        for (b, hex) in [
            (&b""[..], "d41d8cd98f00b204e9800998ecf8427e"),
            (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
            (
                b"The quick brown fox jumps over the lazy dog",
                "9e107d9d372bb6826bd81d3542a419d6",
            ),
        ] {
            assert_eq!(md5_hex(b), hex);
        }
        let vars = parse_env_file(
            "# c\nSPAWN_R2_ENDPOINT=\"http://127.0.0.1:1\"\nexport SPAWN_R2_BUCKET=b\nSPAWN_R2_SECRET_ACCESS_KEY=s3cr3t\n",
        );
        assert_eq!(
            (
                vars["SPAWN_R2_ENDPOINT"].as_str(),
                vars["SPAWN_R2_BUCKET"].as_str(),
                vars["SPAWN_R2_SECRET_ACCESS_KEY"].as_str()
            ),
            ("http://127.0.0.1:1", "b", "s3cr3t")
        );
        for (magic, kind) in [
            (&[0x1f, 0x8b, 0x08, 0x00][..], "gzip"),
            (&[0x28, 0xb5, 0x2f, 0xfd], "zstd"),
            (b"repo/", "plain"),
            (&[0x28, 0xb5], "plain"),
            (&[], "plain"),
        ] {
            assert_eq!(bundle_compression(magic), kind);
        }
        let sql = "SET statement_timeout = 0;\nSET transaction_timeout = 0;\n";
        assert_eq!(
            (server_major("16.15"), server_major("18.6 (Ubuntu)")),
            (16, 18)
        );
        assert!(!without_transaction_timeout(sql, 16).contains("transaction_timeout"));
        assert!(without_transaction_timeout(sql, 16).contains("statement_timeout"));
        assert!(without_transaction_timeout(sql, 17).contains("transaction_timeout"));
        let raw = Path::new("/tmp/restore.sql");
        let filt = Path::new("/tmp/restore.filtered.sql");
        assert_eq!(restore_script_path(raw, None), raw);
        assert_eq!(restore_script_path(raw, Some(filt)), filt);
    }

    #[test]
    fn restore_filter_strips_pg_attver_for_older_servers() {
        let failing =
            "ALTER TABLE ONLY public.spawn_agent_queue ALTER COLUMN id SET (pg_attver=1547231960);";
        let mixed_first =
            "ALTER TABLE ONLY public.t ALTER COLUMN a SET (pg_attver=1547231960, n_distinct=10);";
        let mixed_last =
            "ALTER TABLE ONLY public.t ALTER COLUMN b SET (n_distinct=-0.5, pg_attver=1547231960);";
        let mixed_middle = "ALTER TABLE ONLY public.t ALTER COLUMN c SET (n_distinct=-0.5, pg_attver = 1547231960, n_distinct_inherited=1);";
        let other_only = "ALTER TABLE ONLY public.t ALTER COLUMN d SET (n_distinct=4);";
        let lookalike = "ALTER TABLE ONLY public.t ALTER COLUMN e SET (pg_attver_note=1);";
        let copy_row = "COPY public.notes (body) FROM stdin;\nALTER TABLE ONLY public.spawn_agent_queue ALTER COLUMN id SET (pg_attver=1547231960);\n\\.";
        let sql = [
            "SET statement_timeout = 0;",
            "SET transaction_timeout = 0;",
            failing,
            mixed_first,
            mixed_last,
            mixed_middle,
            other_only,
            lookalike,
            copy_row,
            "",
        ]
        .join("\n");

        let pg16_failing = without_transaction_timeout(failing, 16);
        assert_eq!(pg16_failing, "", "single pg_attver line must be dropped");

        let pg16 = without_transaction_timeout(&sql, 16);
        let (pg16_ddl, pg16_copy) = pg16
            .split_once("COPY public.notes (body) FROM stdin;")
            .expect("COPY header kept");
        assert!(!pg16_ddl.contains("transaction_timeout"), "{pg16_ddl}");
        assert!(
            pg16_ddl.contains("SET statement_timeout = 0;"),
            "{pg16_ddl}"
        );
        assert!(
            !pg16_ddl.contains("ALTER COLUMN id SET"),
            "single pg_attver statement must be dropped: {pg16_ddl}"
        );
        assert!(
            pg16_ddl.contains("ALTER TABLE ONLY public.t ALTER COLUMN a SET (n_distinct=10);"),
            "{pg16_ddl}"
        );
        assert!(
            pg16_ddl.contains("ALTER TABLE ONLY public.t ALTER COLUMN b SET (n_distinct=-0.5);"),
            "{pg16_ddl}"
        );
        assert!(
            pg16_ddl.contains(
                "ALTER TABLE ONLY public.t ALTER COLUMN c SET (n_distinct=-0.5, n_distinct_inherited=1);"
            ),
            "{pg16_ddl}"
        );
        assert!(pg16_ddl.contains(other_only), "{pg16_ddl}");
        assert!(pg16_ddl.contains(lookalike), "{pg16_ddl}");
        assert!(
            !pg16_ddl.contains("pg_attver="),
            "filtered PG16 DDL must drop all pg_attver options: {pg16_ddl}"
        );
        assert!(
            !pg16_ddl.contains("pg_attver ="),
            "filtered PG16 DDL must drop spaced pg_attver options: {pg16_ddl}"
        );
        assert_eq!(
            format!("COPY public.notes (body) FROM stdin;{pg16_copy}"),
            format!("{copy_row}\n")
        );

        let pg17 = without_transaction_timeout(&sql, 17);
        let (pg17_ddl, pg17_copy) = pg17
            .split_once("COPY public.notes (body) FROM stdin;")
            .expect("COPY header kept");
        assert!(
            pg17_ddl.contains("SET transaction_timeout = 0;"),
            "{pg17_ddl}"
        );
        assert!(!pg17_ddl.contains("ALTER COLUMN id SET"), "{pg17_ddl}");
        assert!(
            pg17_ddl.contains("ALTER TABLE ONLY public.t ALTER COLUMN a SET (n_distinct=10);"),
            "{pg17_ddl}"
        );
        assert!(!pg17_ddl.contains("pg_attver="), "{pg17_ddl}");
        assert!(!pg17_ddl.contains("pg_attver ="), "{pg17_ddl}");
        assert_eq!(
            format!("COPY public.notes (body) FROM stdin;{pg17_copy}"),
            format!("{copy_row}\n")
        );

        assert_eq!(without_transaction_timeout(&sql, 18), sql);
        assert_eq!(without_transaction_timeout(&sql, 19), sql);
    }

    #[test]
    fn psql_refuses_call_with_neither_sql_nor_file() {
        let settings = made_up_r2_settings(None);
        let url = parse_pg_url("postgres://u:p@127.0.0.1:5432/db").expect("valid test pg url");
        let err = psql(&settings, &url, "db", None, None)
            .expect_err("psql must refuse a call with neither sql nor file");
        assert!(
            err.contains("neither sql nor file"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn tiers_limits_full_bundle_and_suspect_contract() {
        let now = stamp("20261108-071500");
        assert_eq!(
            tiers_for(now, &[]),
            [Tier::Hourly, Tier::Daily, Tier::Weekly]
        );
        assert_eq!(tiers_for(now, &[stamp("20261108-031500")]), [Tier::Hourly]);
        assert_eq!(
            tiers_for(now, &[stamp("20261102-031500")]),
            [Tier::Hourly, Tier::Daily]
        );
        assert_eq!(
            tiers_for(now, &[stamp("20261101-031500")]),
            [Tier::Hourly, Tier::Daily, Tier::Weekly]
        );
        assert_eq!(
            Tier::Daily.key("20261108-071500"),
            "postgres/daily/spawn-20261108-071500.dump.gpg"
        );
        assert!(within_limit(9_998_300_000, 0, 1_700_000, 10_000_000_000));
        for (h, w, c, lim) in [
            (9_998_300_001, 0, 1_700_000, 10_000_000_000),
            (8_000_000_000, 1_999_999_999, 2, 10_000_000_000),
            (1_000_000, 0, 2, 1_000_000),
        ] {
            assert!(!within_limit(h, w, c, lim));
        }
        let now_ms = 1_760_000_000_000i64;
        assert!(full_bundle(now, &[], now_ms));
        assert!(!full_bundle(
            now,
            &[(stamp("20261102-031500"), true, now_ms - 86_400_000)],
            now_ms
        ));
        assert!(full_bundle(
            now,
            &[
                (stamp("20261031-031500"), true, now_ms - 8 * 86_400_000),
                (stamp("20261107-031500"), false, now_ms - 86_400_000),
            ],
            now_ms,
        ));
        assert_eq!(
            (
                transcript_offset(Some(100), 250),
                transcript_offset(None, 250),
                transcript_offset(Some(300), 250),
                transcript_offset(Some(250), 250)
            ),
            (100, 0, 0, 250)
        );
        assert_eq!(
            copy_events(
                "COPY public.spawn_events (id, agent_id, session_id) FROM stdin;\n1\ta\ts\n2\ta\ts\n1002\ta\ts\n\\.\n"
            ),
            (3, 1002)
        );
        assert_eq!(copy_events("no copy block\n"), (0, 0));
        assert!(
            suspect(100, 2000, None).is_none() && suspect(100, 2000, Some((100, 4000))).is_none()
        );
        assert!(
            suspect(99, 4000, Some((100, 4000))).is_some()
                && suspect(100, 1999, Some((100, 4000))).is_some()
        );
    }

    #[test]
    fn bundle_naming_window_and_scratch_sweep_contract() {
        let at = 1_763_089_509_042_i64;
        let first = super::bundle_name("incr", at, "tar.zst", "ffffffff");
        assert_eq!(
            super::bundle_name("full", at, "tar.zst", "0a1b2c3d"),
            "bundles/full/spawn-bundle-20251114-030509-042-0a1b2c3d.tar.zst.gpg"
        );
        assert_ne!(
            first,
            super::bundle_name("incr", at + 1, "tar.zst", "00000000")
        );
        assert_ne!(first, super::bundle_name("incr", at, "tar.zst", "00000001"));
        let names: Vec<String> = [at - 42, at, at + 57, at + 1_000, at + 86_400_000]
            .into_iter()
            .zip(["ffffffff", "cccccccc", "bbbbbbbb", "99999999", "77777777"])
            .map(|(t, r)| super::bundle_name("incr", t, "tar.zst", r))
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(sorted, names);
        assert!(
            format!(
                "bundles/incr/spawn-bundle-{}.tar.zst.gpg",
                Stamp::at(at - 1_000).text()
            ) < first
        );
        assert_eq!(
            Stamp::parse(&format!("locktest/{first}")).map(|s| s.text()),
            Some("20251114-030509".into())
        );
        assert_eq!(
            (
                super::bundle_put_seconds(0),
                super::bundle_put_seconds(99_999),
                super::bundle_put_seconds(229_000_000)
            ),
            (600, 600, 2890)
        );
        let root = crate::storage::tests::scratch("backup-window-sweep");
        fs::create_dir_all(root.join("agent_a")).unwrap();
        fs::write(root.join("agent_a/new.jsonl"), b"x").unwrap();
        fs::write(root.join("agent_a/old.jsonl"), b"y").unwrap();
        fs::File::options()
            .write(true)
            .open(root.join("agent_a/old.jsonl"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_hours(20 * 24))
            .unwrap();
        let now_ms = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        assert_eq!(
            window_files(&root, now_ms, 14)
                .unwrap()
                .iter()
                .map(|(p, _)| p.as_str())
                .collect::<Vec<_>>(),
            ["agent_a/new.jsonl"]
        );
        fs::create_dir_all(root.join(".spawn-backup-bundle-41-0a1b2c3d0/stage/sync")).unwrap();
        fs::create_dir_all(root.join(".transcripts")).unwrap();
        fs::write(root.join(".backup.lock"), "").unwrap();
        super::sweep_bundle_scratch(&root);
        assert!(
            !root.join(".spawn-backup-bundle-41-0a1b2c3d0").exists()
                && root.join(".transcripts").is_dir()
                && root.join(".backup.lock").is_file()
        );
        let made = super::Scratch::new_in(&root, super::BUNDLE_SCRATCH).unwrap();
        assert!(
            made.path.starts_with(&root)
                && made
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".spawn-backup-bundle-")
        );
        drop(made);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn verify_restored_events_and_scratch_prefix_isolation_contract() {
        let now_ms = 1_794_110_400_000i64;
        let (scratch_ms, fleet_ms) = (now_ms - 86_400_000, now_ms - 21 * 86_400_000);
        let store_answer = json!([
            {"event_id": 1, "at_ms": fleet_ms, "record": {"type": "backup.bundled", "kind": "full", "keys": ["bundles/full/spawn-bundle-20261018-040000.tar.zst.gpg"], "transcripts": {"sizes": {"a.jsonl": 5_000_000}}}},
            {"event_id": 2, "at_ms": scratch_ms, "record": {"type": "backup.bundled", "kind": "full", "keys": ["locktest/bundles/full/spawn-bundle-20261107-040000.tar.zst.gpg"], "transcripts": {"sizes": {"a.jsonl": 9_000_000}}}},
        ]);
        let (fleet, scratch) = (
            read_bundle_records("", &store_answer),
            read_bundle_records("locktest/", &store_answer),
        );
        assert_eq!(
            (
                fleet.len(),
                fleet[0].event_id,
                scratch.len(),
                scratch[0].event_id
            ),
            (1, 1, 1, 2)
        );
        assert!(full_bundle(
            stamp("20261108-040000"),
            &bundle_stamps(&fleet),
            now_ms
        ));
        assert!(!full_bundle(
            stamp("20261108-040000"),
            &bundle_stamps(&scratch),
            now_ms
        ));
        let dumps = json!([
            {"event_id": 3, "at_ms": fleet_ms, "record": {"type": "backup.dumped", "keys": ["postgres/hourly/spawn-20261018-040000.dump.gpg"], "suspect": null}},
            {"event_id": 4, "at_ms": scratch_ms, "record": {"type": "backup.dumped", "keys": ["locktest/postgres/hourly/spawn-20261107-040000.dump.gpg"], "suspect": null}},
        ]);
        assert_eq!(
            read_dump_records("", &dumps)
                .iter()
                .map(|e| e.event_id)
                .collect::<Vec<_>>(),
            [3]
        );
        assert_eq!(
            read_dump_records("locktest/", &dumps)
                .iter()
                .map(|e| e.event_id)
                .collect::<Vec<_>>(),
            [4]
        );
    }

    #[test]
    fn verify_restored_events_live_pg_contract() {
        let Ok(base_url) = std::env::var("SPAWN_TEST_DATABASE_URL") else {
            return;
        };
        let scratch_db = format!(
            "spawn_backup_verify_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut admin = postgres::Client::connect(&base_url, postgres::NoTls).expect("admin pg");
        admin
            .batch_execute(&format!("create database \"{scratch_db}\""))
            .expect("create scratch db");
        let scratch_url = super::url_for_database(&base_url, &scratch_db).expect("scratch url");
        let scoped = super::PostgresStore::connect_with_options(
            &scratch_url,
            &spawn_postgres::ConnectOptions::default(),
        )
        .expect("scoped");
        let setup = (|| -> Result<(), String> {
            scoped.migrate().map_err(|e| format!("migrate: {e}"))?;
            let (agent, session) = (
                spawn_core::id::AgentId::new("agent_b").unwrap(),
                spawn_core::id::SessionId::new("session_b").unwrap(),
            );
            spawn_core::port::EventLog::append(
                &scoped,
                spawn_core::event::NewEvent {
                    agent_id: agent.clone(),
                    session_id: session.clone(),
                    execution_id: None,
                    source: spawn_core::event::Source::Bridge,
                    source_event_id: Some("k1".into()),
                    kind: spawn_core::event::EventKind::MessageReceived {},
                },
            )
            .map_err(|e| format!("append: {e}"))?;
            let mut db = postgres::Client::connect(&scratch_url, postgres::NoTls)
                .map_err(|e| e.to_string())?;
            let ins = "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) values ($1, $2, 'claude', $3::text::jsonb, $4, 2000)";
            for (seq, kind_sql) in [
                (2_i64, "{\"name\":\"notice.received\"}"),
                (3_i64, "{\"name\":\"future.v99_event\",\"detail\":{}}"),
            ] {
                db.execute(ins, &[&agent.as_str(), &session.as_str(), &kind_sql, &seq])
                    .map_err(|e| e.to_string())?;
            }
            if super::verify_restored_events(&base_url, &scratch_db)? != 1 {
                return Err("expected 1 active decoded row".into());
            }
            for (seq, kind_sql) in [
                (
                    4_i64,
                    "{\"name\":\"message.typed\",\"detail\":{\"command_id\":\"not-a-number\"}}",
                ),
                (5_i64, "{\"name\":\"BAD NAME!\",\"detail\":{}}"),
                (6_i64, "42"),
            ] {
                db.execute(ins, &[&agent.as_str(), &session.as_str(), &kind_sql, &seq])
                    .map_err(|e| e.to_string())?;
                let check = super::verify_restored_events(&base_url, &scratch_db);
                db.execute(
                    "delete from spawn_events where session_id = $1 and session_seq = $2",
                    &[&session.as_str(), &seq],
                )
                .map_err(|e| e.to_string())?;
                assert!(
                    matches!(check, Err(ref m) if m.contains("decode restored spawn_events")),
                    "{check:?}"
                );
            }
            Ok(())
        })();
        drop(scoped);
        let _ = admin.batch_execute(&format!("select pg_terminate_backend(pid) from pg_stat_activity where datname = '{scratch_db}' and pid <> pg_backend_pid()"));
        admin
            .batch_execute(&format!("drop database if exists \"{scratch_db}\""))
            .expect("drop");
        setup.expect("backup verify full-table check");
    }

    #[test]
    fn keep_bucket_guard_and_encryption_key_rotation_contract() {
        use super::{KEY_NAME_RULE, find_key, key_name};
        let dir = crate::storage::tests::scratch("backup-keep-keys");
        let file = dir.join("object");
        fs::write(&file, b"bytes").unwrap();
        let make_cfg = |bucket: &str| Settings {
            root: dir.clone(),
            key_file: dir.join("key"),
            r2: R2 {
                endpoint: "http://127.0.0.1:1".into(),
                bucket: bucket.into(),
                ..made_up_r2_settings(None).r2
            },
            prefix: "locktest/x/".into(),
            ..made_up_r2_settings(None)
        };
        let err = put_object(&make_cfg("made-up-keep"), "k", &file, "s", 0, "k1").unwrap_err();
        assert!(err.contains("never writes there") && !err.contains("made-up-keep"));
        for bad in [
            "MADE-UP-KEEP",
            "made-up-keep ",
            " made-up-keep",
            "made-up-Keep",
            "x",
        ] {
            let e = put_object(&make_cfg(bad), "k", &file, "s", 0, "k1").unwrap_err();
            assert!(
                e.contains("not an R2 bucket name")
                    && (bad.trim().len() < 3 || !e.contains(bad.trim()))
            );
        }
        assert!(
            !put_object(&make_cfg("made-up-store"), "k", &file, "s", 0, "k1")
                .unwrap_err()
                .contains("never writes there")
        );
        assert!(
            not_locked_forever("made-up-keep").is_err()
                && not_locked_forever("made-up-store").is_ok()
        );
        assert_eq!(
            (
                key_name(None).as_deref(),
                key_name(Some("k2")).as_deref(),
                key_name(Some("k12")).as_deref()
            ),
            (Ok("k1"), Ok("k2"), Ok("k12"))
        );
        for bad in [
            "k0",
            "K2",
            "k2/..",
            "",
            "k",
            "k01",
            " k2",
            "k2 ",
            MADE_UP_SECRET,
        ] {
            assert_eq!(key_name(Some(bad)).unwrap_err(), KEY_NAME_RULE);
        }
        let (old, new, given, k2p) = (
            dir.join("backup.key"),
            dir.join("backup.key.k1"),
            dir.join("given"),
            dir.join("backup.key.k2"),
        );
        assert_eq!(
            find_key("k1", None, &dir).map(|k| k.file),
            Err(format!("{} (or backup.key)", new.display()))
        );
        fs::write(&old, MADE_UP_SECRET).unwrap();
        assert_eq!(find_key("k1", None, &dir).unwrap().file, old);
        fs::write(&new, MADE_UP_SECRET).unwrap();
        assert_eq!(find_key("k1", None, &dir).unwrap().file, new);
        assert_eq!(
            find_key("k1", Some(given.clone()), &dir).map(|k| k.file),
            Err(given.display().to_string())
        );
        fs::write(&given, MADE_UP_SECRET).unwrap();
        assert_eq!(
            find_key("k1", Some(given.clone()), &dir).unwrap().file,
            given
        );
        assert_eq!(
            find_key("k2", None, &dir).map(|k| k.file),
            Err(k2p.display().to_string())
        );
        fs::write(&k2p, MADE_UP_SECRET).unwrap();
        assert_eq!(find_key("k2", None, &dir).unwrap().file, k2p);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_object_key_rotation_and_store_policy_contract() {
        use super::{
            KEY_NAME_RULE, Key, object_key, record_key, same_key, sealed_alike, store_key_file,
        };
        assert_eq!(
            record_key("backup.dumped", 7, &json!({"sealed_with": "k2"})).as_deref(),
            Ok("k2")
        );
        assert_eq!(
            record_key("backup.dumped", 7, &json!({})).as_deref(),
            Ok("k1")
        );
        assert_eq!(object_key("o", "etag: x\r\n").as_deref(), Ok("k1"));
        assert_eq!(
            object_key("o", "x-amz-meta-spawn-seal: k2\r\n").as_deref(),
            Ok("k2")
        );
        assert_eq!(same_key("k2", "k2"), Ok(()));
        assert_eq!(
            same_key("k2", "k1"),
            Err("record says k2, object says k1".into())
        );
        assert!(
            !record_key(
                "backup.bundled",
                41,
                &json!({"sealed_with": MADE_UP_SECRET})
            )
            .unwrap_err()
            .contains(MADE_UP_SECRET)
        );
        assert!(
            !object_key("p", &format!("x-amz-meta-spawn-seal: {MADE_UP_SECRET}\r\n"))
                .unwrap_err()
                .contains(MADE_UP_SECRET)
        );
        let rec = |id: i64, record: serde_json::Value| super::BundleRecord {
            event_id: id,
            at_ms: id,
            record,
        };
        let k1_a = || rec(1, json!({"kind": "full", "keys": ["a"]}));
        let k1_b = || {
            rec(
                2,
                json!({"kind": "incremental", "sealed_with": "k1", "keys": ["b"]}),
            )
        };
        let k2_c = rec(
            3,
            json!({"kind": "full", "sealed_with": "k2", "keys": ["c"]}),
        );
        assert!(sealed_alike(vec![k1_a(), k1_b()], "k2").is_empty());
        assert_eq!(sealed_alike(vec![k1_a(), k1_b()], "k1").len(), 2);
        assert_eq!(
            sealed_alike(vec![k1_a(), k1_b(), k2_c], "k2")
                .iter()
                .map(|e| e.event_id)
                .collect::<Vec<_>>(),
            [3]
        );
        assert!(
            sealed_alike(
                vec![rec(
                    4,
                    json!({"sealed_with": MADE_UP_SECRET, "keys": ["d"]})
                )],
                "k1"
            )
            .is_empty()
        );
        let k1 = std::path::PathBuf::from("/made-up/backup.key.k1");
        let k2 = Key {
            name: "k2".into(),
            file: "/made-up/backup.key.k2".into(),
        };
        let refused: Result<Key, String> = Err(format!("SPAWN_BACKUP_SEAL_KEY {KEY_NAME_RULE}"));
        assert_eq!(
            store_key_file(&Ok(k2.clone()), true, || k1.clone()),
            Ok(k2.file.clone())
        );
        assert_eq!(
            store_key_file(&refused, true, || k1.clone()),
            Err(refused.clone().unwrap_err())
        );
        assert_eq!(
            store_key_file(&refused, false, || k1.clone()),
            Ok(k1.clone())
        );
        assert_eq!(
            store_key_file(&Ok(k2.clone()), false, || k1.clone()),
            Ok(k2.file)
        );
    }

    #[test]
    fn keep_credentials_r2_and_backup_key_fallback_contract() {
        use super::{find_key_with_credentials, resolve_backup_r2};
        let dir = crate::storage::tests::scratch("backup-wave-k3");
        let (home, cred_dir, key_dir) = (dir.join("home"), dir.join("cred"), dir.join("keys"));
        let spawn_cfg = home.join(".config/spawn");
        for d in [&spawn_cfg, &cred_dir, &key_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let r2_env = spawn_cfg.join("r2.env");
        write_mode(
            &r2_env,
            "SPAWN_R2_ENDPOINT=https://legacy.r2.example\nSPAWN_R2_BUCKET=spawn-store\nSPAWN_R2_ACCESS_KEY_ID=legacy_id\nSPAWN_R2_SECRET_ACCESS_KEY=legacy_sec\n",
            0o600,
        );
        assert_eq!(
            resolve_backup_r2(Some(&cred_dir), None, &home, |_| None)
                .unwrap()
                .access_key,
            "legacy_id"
        );
        let cred_r2 = cred_dir.join("r2.credentials");
        write_mode(
            &cred_r2,
            "SPAWN_R2_ENDPOINT=https://keep.r2.example\nSPAWN_R2_BUCKET=keep-bkt\nSPAWN_R2_ACCESS_KEY_ID=keep_id\nSPAWN_R2_SECRET_ACCESS_KEY=keep_sec\n",
            0o400,
        );
        let keep = resolve_backup_r2(Some(&cred_dir), Some(r2_env.clone()), &home, |_| {
            Some("ignored".into())
        })
        .unwrap();
        assert_eq!(
            (
                keep.access_key.as_str(),
                keep.secret_key.as_str(),
                keep.bucket.as_str()
            ),
            ("keep_id", "keep_sec", "keep-bkt")
        );
        write_mode(
            &cred_r2,
            "SPAWN_R2_ENDPOINT=https://keep.r2.example\nSPAWN_R2_BUCKET=keep-bkt\nSPAWN_R2_ACCESS_KEY_ID=keep_id\n",
            0o400,
        );
        let err_missing = resolve_backup_r2(Some(&cred_dir), Some(r2_env), &home, |_| {
            Some("env-must-not-rescue".into())
        })
        .unwrap_err();
        assert!(
            err_missing.starts_with("credential r2.credentials")
                && !err_missing.contains("keep_id")
        );
        fs::set_permissions(&cred_r2, fs::Permissions::from_mode(0o644)).unwrap();
        let err_mode = resolve_backup_r2(Some(&cred_dir), None, &home, |_| None).unwrap_err();
        assert!(
            err_mode.starts_with("credential r2.credentials") && !err_mode.contains("keep_sec")
        );
        let (disk_k1, cred_alias, primary_cred) = (
            key_dir.join("backup.key.k1"),
            cred_dir.join("backup.encryption-key"),
            cred_dir.join("backup.key.k1"),
        );
        write_mode(&disk_k1, MADE_UP_SECRET, 0o600);
        assert_eq!(
            find_key_with_credentials("k1", Some(&cred_dir), None, &key_dir)
                .unwrap()
                .file,
            disk_k1
        );
        write_mode(&cred_alias, MADE_UP_SECRET, 0o400);
        assert_eq!(
            find_key_with_credentials("k1", Some(&cred_dir), None, &key_dir)
                .unwrap()
                .file,
            cred_alias
        );
        write_mode(&primary_cred, MADE_UP_SECRET, 0o400);
        assert_eq!(
            find_key_with_credentials("k1", Some(&cred_dir), Some(disk_k1), &key_dir)
                .unwrap()
                .file,
            primary_cred
        );
        assert!(find_key_with_credentials("k2", Some(&cred_dir), None, &key_dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_files_reject_symlinks_and_broad_modes() {
        use super::private_file;
        let dir = crate::storage::tests::scratch("backup-private-mode");
        let secret = dir.join("secret");
        write_mode(&secret, "SPAWN_R2_ENDPOINT=https://x\n", 0o400);
        assert!(private_file(&secret, "the secret").is_ok());
        write_mode(&secret, "x", 0o600);
        assert!(private_file(&secret, "the secret").is_ok());
        write_mode(&secret, "x", 0o700);
        assert!(
            private_file(&secret, "the secret")
                .unwrap_err()
                .contains("must be 600")
        );
        write_mode(&secret, "x", 0o600);
        let link = dir.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        assert!(private_file(&link, "the secret").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    enum Answer {
        Whole,
        WholeCutAt(usize),
        Ranged,
        RangedCutAfter(usize),
        NotFound,
    }

    fn serve_object(
        body: Vec<u8>,
        etag: String,
        behaviour: fn(usize, Option<u64>) -> Answer,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::{
            fmt::Write as _,
            io::{BufRead, BufReader, Write},
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            for (idx, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut range, mut if_match) = (None::<u64>, None::<String>);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((n, v)) = line.split_once(':') {
                        if n.eq_ignore_ascii_case("if-match") {
                            if_match = Some(v.trim().trim_matches('"').into());
                        } else if n.eq_ignore_ascii_case("range") {
                            range = v
                                .trim()
                                .trim_start_matches("bytes=")
                                .trim_end_matches('-')
                                .parse()
                                .ok();
                        }
                    }
                }
                let mark = match &if_match {
                    None => "",
                    Some(t) if *t == etag => "+if-match",
                    Some(_) => "+if-match-other",
                };
                seen.lock().unwrap().push(format!(
                    "{}{mark}",
                    range.map_or("-".into(), |a| a.to_string())
                ));
                let (total, from_r) = (body.len(), usize::try_from(range.unwrap_or(0)).unwrap());
                let (status, from, send) = match behaviour(idx, range) {
                    Answer::Whole => (200, 0, total),
                    Answer::WholeCutAt(c) => (200, 0, c),
                    Answer::Ranged => (206, from_r, total - from_r),
                    Answer::RangedCutAfter(b) => (206, from_r, b.min(total - from_r)),
                    Answer::NotFound => {
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        continue;
                    }
                };
                let mut head = format!(
                    "HTTP/1.1 {status} {}\r\nETag: \"{etag}\"\r\nx-amz-meta-sha256: made-up\r\nContent-Length: {}\r\nConnection: close\r\n",
                    if status == 206 {
                        "Partial Content"
                    } else {
                        "OK"
                    },
                    total - from
                );
                if status == 206 {
                    let _ = write!(
                        head,
                        "Content-Range: bytes {from}-{}/{total}\r\n",
                        total - 1
                    );
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body[from..from + send]);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), log)
    }

    #[test]
    fn r2_range_resume_etag_and_listing_contract() {
        let body: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let etag = md5_hex(&body);
        let run_get = |ep: String| {
            let mut s = made_up_r2_settings(None);
            s.r2.endpoint = ep;
            super::get_object_with(&s, "bundles/made-up.tar.zst.gpg", |_| 0)
        };
        let (ep, log) = serve_object(body.clone(), etag.clone(), |i, _| {
            if i == 0 {
                Answer::WholeCutAt(100_000)
            } else {
                Answer::Ranged
            }
        });
        let (got, hdrs) = run_get(ep).unwrap().unwrap();
        assert_eq!(got, body);
        assert!(hdrs.to_ascii_lowercase().contains("x-amz-meta-sha256"));
        assert_eq!(log.lock().unwrap().as_slice(), ["-", "100000+if-match"]);
        let (ep, log) = serve_object(body.clone(), "0".repeat(32), |i, _| {
            if i == 0 {
                Answer::WholeCutAt(100_000)
            } else {
                Answer::Ranged
            }
        });
        assert!(
            run_get(ep).unwrap_err().contains("not the ETag") && log.lock().unwrap().len() == 2
        );
        let (ep, log) = serve_object(body.clone(), "0".repeat(32), |_, _| Answer::Whole);
        assert_eq!(
            (run_get(ep).unwrap().unwrap().0, log.lock().unwrap().len()),
            (body.clone(), 1)
        );
        let (ep, log) = serve_object(body.clone(), etag, |i, _| {
            if i == 0 {
                Answer::WholeCutAt(50_000)
            } else {
                Answer::Whole
            }
        });
        assert_eq!(run_get(ep).unwrap().unwrap().0, body);
        let reqs = log.lock().unwrap().clone();
        assert_eq!(
            (
                reqs.first().map(String::as_str),
                reqs.last().map(String::as_str)
            ),
            (Some("-"), Some("-"))
        );
        let (ep, log) = serve_object(
            body.clone(),
            "0123456789abcdef0123456789abcdef-2".into(),
            |i, _| {
                if i == 0 {
                    Answer::WholeCutAt(10_000)
                } else {
                    Answer::RangedCutAfter(10_000)
                }
            },
        );
        assert!(
            run_get(ep)
                .unwrap_err()
                .contains("60000 of 300000 bytes after 6 attempts")
                && log.lock().unwrap().len() == 6
        );
        let (ep, log) = serve_object(body, "x".into(), |_, _| Answer::NotFound);
        assert!(run_get(ep).unwrap().is_none() && log.lock().unwrap().len() == 1);
    }

    #[test]
    fn get_object_to_file_writes_dest_and_removes_scratch() {
        let body: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let etag = md5_hex(&body);
        let dir = std::env::temp_dir().join(format!(
            "spawn-get-to-file-{}-{}",
            std::process::id(),
            random_hex(6).unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("bundle.gpg");
        let (ep, log) = serve_object(body.clone(), etag, |_, _| Answer::Whole);
        let mut settings = made_up_r2_settings(None);
        settings.r2.endpoint = ep;
        let headers = get_object_to_file(&settings, "bundles/made-up.tar.zst.gpg", &dest)
            .unwrap()
            .expect("object present");
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(headers.to_ascii_lowercase().contains("x-amz-meta-sha256"));
        assert_eq!(log.lock().unwrap().as_slice(), ["-"]);
        let entries = || {
            let mut names: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        // The resumable scratch directory lives next to the destination and
        // must be gone after the same-filesystem rename.
        assert_eq!(entries(), vec!["bundle.gpg".to_string()]);

        let missing = dir.join("missing.gpg");
        let (ep, _log) = serve_object(body, "x".into(), |_, _| Answer::NotFound);
        settings.r2.endpoint = ep;
        assert!(
            get_object_to_file(&settings, "bundles/absent.gpg", &missing)
                .unwrap()
                .is_none()
        );
        assert!(!missing.exists());
        assert_eq!(entries(), vec!["bundle.gpg".to_string()]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn r2_listing_and_response_helpers_contract() {
        let (e1, t1) = parse_listing(
            "<ListBucketResult><Contents><Key>a</Key><Size>10</Size></Contents><Contents><Key>b</Key><Size>25</Size></Contents><IsTruncated>true</IsTruncated><NextContinuationToken>dG9rZW4=</NextContinuationToken></ListBucketResult>",
        );
        assert_eq!(
            (e1, t1.as_deref()),
            (vec![("a".into(), 10), ("b".into(), 25)], Some("dG9rZW4="))
        );
        assert_eq!(
            parse_listing(
                "<ListBucketResult><Contents><Key>c</Key><Size>5</Size></Contents><IsTruncated>false</IsTruncated></ListBucketResult>"
            ),
            (vec![("c".into(), 5)], None)
        );
        let (tagged, _) = parse_listing_tagged(
            "<ListBucketResult><Contents><Key>a</Key><Size>3</Size><ETag>&quot;0CC175B9C0F1B6A831C399E269772661&quot;</ETag></Contents><Contents><Key>b</Key><Size>4</Size><ETag>\"92eb5ffee6ae2fec3ad71c777531578f\"</ETag></Contents><IsTruncated>false</IsTruncated></ListBucketResult>",
        );
        assert_eq!(
            tagged
                .iter()
                .map(|l| (l.key.as_str(), l.size, l.etag.as_str()))
                .collect::<Vec<_>>(),
            [
                ("a", 3, "0cc175b9c0f1b6a831c399e269772661"),
                ("b", 4, "92eb5ffee6ae2fec3ad71c777531578f")
            ]
        );
        let first = get_options(0, None);
        assert!(
            first.contains("max-time = \"4696\"")
                && first.contains("speed-limit = \"4096\"")
                && !first.contains("continue-at")
        );
        let rest = get_options(92_749_617, Some(146_466_171 - 92_749_617));
        assert!(
            rest.contains("continue-at = \"92749617\"") && rest.contains("max-time = \"1419\"")
        );
        assert_eq!(
            (1..=5).map(get_pause_secs).collect::<Vec<_>>(),
            [5, 15, 30, 60, 120]
        );
        assert_eq!(
            object_length(
                206,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 92749617-146466170/146466171\r\nContent-Length: 53716554\r\n"
            ),
            Some(146_466_171)
        );
        assert_eq!(
            object_length(200, "HTTP/1.1 200 OK\r\nContent-Length: 146466171\r\n"),
            Some(146_466_171)
        );
        assert_eq!(
            object_length(206, "HTTP/1.1 200 OK\r\nContent-Length: 146466171\r\n"),
            None
        );
        assert!(
            is_plain_md5("0123456789abcdef0123456789abcdef")
                && !is_plain_md5("0123456789abcdef0123456789abcdef-3")
                && !is_plain_md5("")
        );
        assert_eq!(
            super::last_status("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n"),
            Some(200)
        );
        let late = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */146466171\r\n";
        assert_eq!(
            (super::last_status(late), super::unsatisfiable_length(late)),
            (Some(416), Some(146_466_171))
        );
    }

    #[test]
    fn backup_budget_counts_only_backup_prefixes_contract() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let mut settings = made_up_r2_settings(None);
        assert_eq!(
            super::backup_budget_prefixes(&settings),
            vec!["postgres/", "bundles/"]
        );
        settings.prefix = "scratch/x/".into();
        assert_eq!(
            super::backup_budget_prefixes(&settings),
            vec!["scratch/x/postgres/", "scratch/x/bundles/"]
        );

        let objects = [
            ("postgres/hourly/spawn-1.dump.gpg", 120_u64),
            ("bundles/full/spawn-bundle-1.tar.zst.gpg", 340_u64),
            ("artifacts/sha256/aa/deadbeef", 99_000_000_000_u64),
            ("raw-sessions/v1/n252/seg.srw1", 11_000_000_000_u64),
        ];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_prefixes = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_bg = Arc::clone(&seen_prefixes);
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let target = first.split_whitespace().nth(1).unwrap_or("");
                let prefix = target
                    .split('?')
                    .nth(1)
                    .and_then(|q| {
                        q.split('&').find_map(|kv| {
                            kv.strip_prefix("prefix=").map(|v| v.replace("%2F", "/"))
                        })
                    })
                    .unwrap_or_default();
                seen_bg.lock().unwrap().push(prefix.clone());
                let mut xml = String::from("<ListBucketResult>");
                for (key, size) in objects {
                    if key.starts_with(&prefix) {
                        xml.push_str(&format!(
                            "<Contents><Key>{key}</Key><Size>{size}</Size></Contents>"
                        ));
                    }
                }
                xml.push_str("<IsTruncated>false</IsTruncated></ListBucketResult>");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                    xml.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let mut root_settings = made_up_r2_settings(None);
        root_settings.r2.endpoint = format!("http://{addr}");
        let held = super::held_backup_bytes(&root_settings).unwrap();
        handle.join().unwrap();
        assert_eq!(held, 460);
        assert_eq!(
            seen_prefixes.lock().unwrap().as_slice(),
            ["postgres/", "bundles/"]
        );
    }

    #[test]
    fn r2_requests_are_signed_in_rust_with_plain_curl_options() {
        use super::{Req, curl_config, listing_query, put_new_headers, upload_option};
        let mut settings = made_up_r2_settings(Some("k2"));
        settings.r2.endpoint = "http://127.0.0.1:9000/".into();
        let cfg = |r: &Req<'_>| {
            curl_config(
                &settings,
                r,
                Path::new("/b"),
                Path::new("/h"),
                1_369_353_600,
            )
            .unwrap()
        };
        let query = listing_query(Some("store/m/"), Some("1/x y+t="));
        let list = cfg(&Req {
            query: &query,
            ..Req::new("GET", "")
        });
        let put_headers = put_new_headers(&settings, "ab12");
        let opts = upload_option(Path::new("/m/s.gpg")).unwrap();
        let put = cfg(&Req {
            headers: &put_headers,
            options: &opts,
            ..Req::new("PUT", "store/x")
        });
        let head = cfg(&Req::new("HEAD", "a b"));
        assert!(list.contains("url = \"http://127.0.0.1:9000/made-up-store/?continuation-token=1%2Fx%20y%2Bt%3D&list-type=2&max-keys=1000&prefix=store%2Fm%2F\"\n"));
        assert!(
            put.ends_with("upload-file = \"/m/s.gpg\"\n")
                && head.contains("/made-up-store/a%20b\"\n")
                && head.contains("\nhead\n")
        );
        for (c, signed) in [
            (&list, "host;x-amz-content-sha256;x-amz-date"),
            (
                &put,
                "content-type;host;if-none-match;x-amz-content-sha256;x-amz-date;x-amz-meta-sha256;x-amz-meta-spawn-seal",
            ),
            (&head, "host;x-amz-content-sha256;x-amz-date"),
        ] {
            let h: std::collections::BTreeMap<_, _> = config_headers(c).into_iter().collect();
            assert_eq!(
                (h["host"].as_str(), h["x-amz-date"].as_str()),
                ("127.0.0.1:9000", "20130524T000000Z")
            );
            assert_eq!(h["x-amz-content-sha256"], "UNSIGNED-PAYLOAD");
            assert!(h["authorization"].starts_with(&format!("AWS4-HMAC-SHA256 Credential=made-up-access-id-136/20130524/auto/s3/aws4_request, SignedHeaders={signed}, Signature=")));
            assert!(
                !c.contains("aws-sigv4")
                    && !c.contains("user = ")
                    && !c.contains(&settings.r2.secret_key)
            );
        }
        assert!(
            put.contains("header = \"If-None-Match: *\"\n")
                && put.contains("x-amz-meta-spawn-seal: k2")
        );
    }

    #[test]
    fn r2_curl_config_rejects_injection_and_unsafe_endpoints() {
        use super::{Req, curl_config, upload_option};
        let mut settings = made_up_r2_settings(None);
        let config = |s: &Settings, body: &Path, headers: &Path| {
            curl_config(s, &Req::new("GET", "k"), body, headers, 1)
        };
        for endpoint in [
            "https://r2.example\nurl = \"http://evil\"",
            "http://169.254.169.254",
            "file:///etc/passwd",
        ] {
            settings.r2.endpoint = endpoint.into();
            assert!(
                config(&settings, Path::new("/b"), Path::new("/h")).is_err(),
                "{endpoint:?}"
            );
        }
        settings.r2.endpoint = "http://127.0.0.1:9000".into();
        assert!(config(&settings, Path::new("/b"), Path::new("/h")).is_ok());
        settings.r2.endpoint = "https://r2.example".into();
        for bad in ["/tmp/a\nb", "/tmp/a\rb", "/tmp/a\0b"] {
            assert!(config(&settings, Path::new(bad), Path::new("/h")).is_err());
            assert!(config(&settings, Path::new("/b"), Path::new(bad)).is_err());
            assert!(upload_option(Path::new(bad)).is_err());
        }
    }
}

#[cfg(test)]
mod audit_tests;
