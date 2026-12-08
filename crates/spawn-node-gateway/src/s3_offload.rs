//! Opt-in S3 / Cloudflare R2 / Tencent COS artifact offload via pure-Rust AWS
//! SigV4 signing (`ring::hmac` + `sha2::Sha256`) and `curl --config -` stdin
//! transport (zero new Cargo dependencies, zero credentials in argv or env).
//!
//! When configured via `SPAWN_NODE_ARTIFACTS_S3_*` and Keep's
//! `$CREDENTIALS_DIRECTORY/artifacts-s3.credentials` (or
//! `SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE`), artifacts at or above
//! [`S3OffloadConfig::min_bytes`] uploaded to the admin bridge are mirrored to
//! object storage and marked with a sidecar `<artifact>.s3` file. Mirrored
//! artifacts in job grants and `registry-manifest.json` are served directly as
//! short-lived presigned `https://` URLs; unmirrored or transient-failure
//! artifacts transparently serve from the local gateway.

use std::collections::{HashSet, VecDeque};
use std::fmt::{self, Write as _};
use std::fs::OpenOptions;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use ring::hmac;
use rustix::fs::OFlags;
use sha2::{Digest as _, Sha256};
use spawn_cas::Digest;
use zeroize::Zeroizing;

use crate::artifacts;
use crate::config::ENV_CREDENTIALS_DIRECTORY;

/// Environment variable setting the S3-compatible HTTPS endpoint (`https://host[:port]`).
pub const ENV_S3_ENDPOINT: &str = "SPAWN_NODE_ARTIFACTS_S3_ENDPOINT";
/// Environment variable naming the destination S3/R2/COS bucket.
pub const ENV_S3_BUCKET: &str = "SPAWN_NODE_ARTIFACTS_S3_BUCKET";
/// Environment variable overriding the SigV4 signing region (default `auto`).
pub const ENV_S3_REGION: &str = "SPAWN_NODE_ARTIFACTS_S3_REGION";
/// Environment variable overriding the object key prefix (default `artifacts/`).
pub const ENV_S3_PREFIX: &str = "SPAWN_NODE_ARTIFACTS_S3_PREFIX";
/// Environment variable setting the presigned GET TTL in seconds (clamped `60..=3600`, default `900`).
pub const ENV_S3_PRESIGN_TTL_SECS: &str = "SPAWN_NODE_ARTIFACTS_S3_PRESIGN_TTL_SECS";
/// Environment variable setting the minimum artifact byte size to offload (default `262144`).
pub const ENV_S3_MIN_BYTES: &str = "SPAWN_NODE_ARTIFACTS_S3_MIN_BYTES";
/// Environment variable naming the S3 credentials file (`ACCESS_KEY_ID` / `SECRET_ACCESS_KEY`).
pub const ENV_S3_CREDENTIALS_FILE: &str = "SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE";
/// Keep credential filename under `$CREDENTIALS_DIRECTORY` for S3 artifact offload.
pub const CREDENTIAL_S3_FILE: &str = "artifacts-s3.credentials";

/// Default SigV4 signing region (works with Cloudflare R2 and S3-compatible endpoints).
pub const DEFAULT_S3_REGION: &str = "auto";
/// Default object key prefix inside the bucket.
pub const DEFAULT_S3_PREFIX: &str = "artifacts/";
/// Default presigned GET lifetime in seconds (15 minutes).
pub const DEFAULT_S3_PRESIGN_TTL_SECS: u64 = 900;
/// Minimum allowed presigned GET lifetime in seconds.
pub const MIN_S3_PRESIGN_TTL_SECS: u64 = 60;
/// Maximum allowed presigned GET lifetime in seconds.
pub const MAX_S3_PRESIGN_TTL_SECS: u64 = 3600;
/// Default minimum artifact size (256 KiB) eligible for S3 offload.
pub const DEFAULT_S3_MIN_BYTES: u64 = 262_144;
/// Maximum accepted credential file byte length.
pub const MAX_S3_CREDENTIALS_FILE: u64 = 8192;

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const AWS4_ALGO: &str = "AWS4-HMAC-SHA256";
const S3_SERVICE: &str = "s3";

static MARKER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Validated opt-in configuration for S3-compatible artifact offload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3OffloadConfig {
    /// Normalized `https://<host>[:<port>]` endpoint without trailing slash.
    pub endpoint: String,
    /// Normalized lowercase HTTP `Host` header value (`host` or `host:port`).
    pub host: String,
    /// Target bucket name.
    pub bucket: String,
    /// SigV4 signing region (e.g. `auto`, `us-east-1`).
    pub region: String,
    /// Normalized object key prefix (`""` or `<segments>/`).
    pub prefix: String,
    /// Maximum presigned GET TTL in seconds (`60..=3600`).
    pub presign_ttl_secs: u64,
    /// Minimum blob length in bytes required before mirroring to S3.
    pub min_bytes: u64,
    /// Path to the S3 credentials file (never logs secret values).
    pub credentials_file: PathBuf,
}

impl S3OffloadConfig {
    /// Parse S3 offload configuration from `env`, returning `Ok(None)` only when
    /// none of the S3 offload variables or Keep credential file are present.
    ///
    /// Partial configurations (for example an endpoint without a bucket or
    /// credentials) fail closed.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let non_empty = |name: &str| {
            env(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let keep_path = non_empty(ENV_CREDENTIALS_DIRECTORY)
            .map(|dir| PathBuf::from(dir).join(CREDENTIAL_S3_FILE));
        let keep_exists = match &keep_path {
            Some(path) => match std::fs::symlink_metadata(path) {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(format!("credential {CREDENTIAL_S3_FILE}: {error}")),
            },
            None => false,
        };

        let endpoint_raw = non_empty(ENV_S3_ENDPOINT);
        let bucket_raw = non_empty(ENV_S3_BUCKET);
        let region_raw = non_empty(ENV_S3_REGION);
        let prefix_raw = non_empty(ENV_S3_PREFIX);
        let ttl_raw = non_empty(ENV_S3_PRESIGN_TTL_SECS);
        let min_bytes_raw = non_empty(ENV_S3_MIN_BYTES);
        let creds_env_raw = non_empty(ENV_S3_CREDENTIALS_FILE);

        let any_configured = endpoint_raw.is_some()
            || bucket_raw.is_some()
            || region_raw.is_some()
            || prefix_raw.is_some()
            || ttl_raw.is_some()
            || min_bytes_raw.is_some()
            || creds_env_raw.is_some()
            || keep_exists;
        if !any_configured {
            return Ok(None);
        }

        let endpoint_str = endpoint_raw.ok_or_else(|| format!("{ENV_S3_ENDPOINT} is not set"))?;
        let (endpoint, host) = parse_endpoint(&endpoint_str, false)?;

        let bucket = bucket_raw.ok_or_else(|| format!("{ENV_S3_BUCKET} is not set"))?;
        if !is_valid_bucket(&bucket) {
            return Err(format!(
                "{ENV_S3_BUCKET} must be 3..=63 lowercase [a-z0-9.-] starting/ending alphanumeric with no '..'"
            ));
        }

        let region = region_raw.unwrap_or_else(|| DEFAULT_S3_REGION.to_string());
        if !is_valid_region(&region) {
            return Err(format!(
                "{ENV_S3_REGION} must be 1..=64 ASCII [a-z0-9-] characters"
            ));
        }

        let prefix = match prefix_raw {
            Some(raw) => normalize_prefix(&raw)?,
            None => DEFAULT_S3_PREFIX.to_string(),
        };

        let presign_ttl_secs = match ttl_raw {
            Some(raw) => raw
                .parse::<u64>()
                .map_err(|_| format!("{ENV_S3_PRESIGN_TTL_SECS} must be a non-negative integer"))?
                .clamp(MIN_S3_PRESIGN_TTL_SECS, MAX_S3_PRESIGN_TTL_SECS),
            None => DEFAULT_S3_PRESIGN_TTL_SECS,
        };

        let min_bytes = match min_bytes_raw {
            Some(raw) => raw
                .parse::<u64>()
                .map_err(|_| format!("{ENV_S3_MIN_BYTES} must be a non-negative integer"))?,
            None => DEFAULT_S3_MIN_BYTES,
        };

        let credentials_file = if keep_exists {
            keep_path.ok_or_else(|| format!("credential {CREDENTIAL_S3_FILE} unavailable"))?
        } else if let Some(path_str) = creds_env_raw {
            let path = PathBuf::from(path_str);
            if !path.is_absolute() {
                return Err(format!(
                    "{ENV_S3_CREDENTIALS_FILE} must be an absolute path"
                ));
            }
            path
        } else {
            return Err(format!(
                "S3 offload requires $CREDENTIALS_DIRECTORY/{CREDENTIAL_S3_FILE} or {ENV_S3_CREDENTIALS_FILE}"
            ));
        };

        Ok(Some(Self {
            endpoint,
            host,
            bucket,
            region,
            prefix,
            presign_ttl_secs,
            min_bytes,
            credentials_file,
        }))
    }

    /// Names of S3 offload variables that differ between `before` and `after`
    /// for SIGHUP reload immutability reporting.
    pub fn changed_env_keys(before: Option<&Self>, after: Option<&Self>) -> Vec<&'static str> {
        if before == after {
            return Vec::new();
        }
        match (before, after) {
            (Some(a), Some(b)) => [
                (ENV_S3_ENDPOINT, a.endpoint != b.endpoint),
                (ENV_S3_BUCKET, a.bucket != b.bucket),
                (ENV_S3_REGION, a.region != b.region),
                (ENV_S3_PREFIX, a.prefix != b.prefix),
                (
                    ENV_S3_PRESIGN_TTL_SECS,
                    a.presign_ttl_secs != b.presign_ttl_secs,
                ),
                (ENV_S3_MIN_BYTES, a.min_bytes != b.min_bytes),
                (
                    ENV_S3_CREDENTIALS_FILE,
                    a.credentials_file != b.credentials_file,
                ),
            ]
            .into_iter()
            .filter_map(|(name, changed)| changed.then_some(name))
            .collect(),
            _ => vec![ENV_S3_ENDPOINT, ENV_S3_BUCKET, ENV_S3_CREDENTIALS_FILE],
        }
    }
}

/// Access and secret keys loaded fail-closed and zeroized on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct S3Credentials {
    access_key_id: Zeroizing<String>,
    secret_access_key: Zeroizing<String>,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &"<hidden>")
            .field("secret_access_key", &"<hidden>")
            .finish()
    }
}

impl S3Credentials {
    /// Construct credentials directly in memory, wrapping keys in [`Zeroizing`].
    pub fn from_parts(access_key_id: &str, secret_access_key: &str) -> Result<Self, String> {
        validate_cred_value("ACCESS_KEY_ID", access_key_id)?;
        validate_cred_value("SECRET_ACCESS_KEY", secret_access_key)?;
        Ok(Self {
            access_key_id: Zeroizing::new(access_key_id.to_string()),
            secret_access_key: Zeroizing::new(secret_access_key.to_string()),
        })
    }

    /// Load `ACCESS_KEY_ID` and `SECRET_ACCESS_KEY` from `path` without
    /// following symlinks, requiring a regular file of mode `0400` or `0600`.
    pub fn load(path: &Path) -> Result<Self, String> {
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(CREDENTIAL_S3_FILE);
        let flags = (OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC)
            .bits()
            .cast_signed();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
            .map_err(|error| format!("S3 credentials file {label}: {error}"))?;
        let meta = file
            .metadata()
            .map_err(|error| format!("S3 credentials file {label}: {error}"))?;
        if !meta.file_type().is_file() {
            return Err(format!(
                "S3 credentials file {label} must be a regular file"
            ));
        }
        let mode = meta.permissions().mode() & 0o7777;
        if mode != 0o400 && mode != 0o600 {
            return Err(format!(
                "S3 credentials file {label} has mode {mode:o}: must be 0400 or 0600"
            ));
        }
        if meta.len() == 0 {
            return Err(format!("S3 credentials file {label} is empty"));
        }
        if meta.len() > MAX_S3_CREDENTIALS_FILE {
            return Err(format!(
                "S3 credentials file {label} exceeds {MAX_S3_CREDENTIALS_FILE} bytes"
            ));
        }
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(MAX_S3_CREDENTIALS_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("S3 credentials file {label}: {error}"))?;
        if bytes.len() as u64 > MAX_S3_CREDENTIALS_FILE {
            return Err(format!(
                "S3 credentials file {label} exceeds {MAX_S3_CREDENTIALS_FILE} bytes"
            ));
        }
        let raw_bytes = std::mem::take(&mut *bytes);
        let text = Zeroizing::new(
            String::from_utf8(raw_bytes)
                .map_err(|_| format!("S3 credentials file {label} is not valid UTF-8"))?,
        );
        Self::parse_text(&text, label)
    }

    fn parse_text(text: &str, label: &str) -> Result<Self, String> {
        let mut access_key: Option<Zeroizing<String>> = None;
        let mut secret_key: Option<Zeroizing<String>> = None;
        for (idx, raw_line) in text.lines().enumerate() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                return Err(format!(
                    "S3 credentials file {label} line {} has no '='",
                    idx + 1
                ));
            };
            let key = key.trim();
            let val = strip_matching_quotes(val.trim());
            match key {
                "ACCESS_KEY_ID" => {
                    if access_key.is_some() {
                        return Err(format!("S3 credentials file {label} repeats ACCESS_KEY_ID"));
                    }
                    validate_cred_value("ACCESS_KEY_ID", val)?;
                    access_key = Some(Zeroizing::new(val.to_string()));
                }
                "SECRET_ACCESS_KEY" => {
                    if secret_key.is_some() {
                        return Err(format!(
                            "S3 credentials file {label} repeats SECRET_ACCESS_KEY"
                        ));
                    }
                    validate_cred_value("SECRET_ACCESS_KEY", val)?;
                    secret_key = Some(Zeroizing::new(val.to_string()));
                }
                other => {
                    return Err(format!(
                        "S3 credentials file {label} has unknown key {other:?}"
                    ));
                }
            }
        }
        Ok(Self {
            access_key_id: access_key
                .ok_or_else(|| format!("S3 credentials file {label} missing ACCESS_KEY_ID"))?,
            secret_access_key: secret_key
                .ok_or_else(|| format!("S3 credentials file {label} missing SECRET_ACCESS_KEY"))?,
        })
    }
}

/// Maximum digests remembered in memory as already mirrored. Past this the
/// oldest entry is evicted (FIFO); an evicted digest is transparently
/// re-learned from its `<artifact>.s3` sidecar on the next
/// [`S3Offload::has_mirrored`] check, so eviction costs one `lstat`, never a
/// re-upload. At ~100 bytes per owned [`Digest`] plus set/queue slots this
/// caps the cache at a few MiB instead of growing with every artifact the
/// gateway process ever mirrored.
pub const MAX_MIRRORED_CACHE: usize = 16_384;

/// Bounded FIFO set of digests known to be mirrored.
///
/// `set` answers membership; `order` holds the same digests oldest-first so
/// the front is the eviction victim. Both always contain exactly the same
/// digests and never exceed `capacity`.
#[derive(Debug)]
struct MirroredCache {
    set: HashSet<Digest>,
    order: VecDeque<Digest>,
    capacity: usize,
}

impl MirroredCache {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn contains(&self, digest: &Digest) -> bool {
        self.set.contains(digest)
    }

    /// Records `digest`, evicting the oldest entries while over capacity. A
    /// digest already present keeps its position (mirrored state is
    /// immutable, so there is nothing to refresh).
    fn insert(&mut self, digest: &Digest) {
        if self.capacity == 0 || self.set.contains(digest) {
            return;
        }
        while self.set.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.set.remove(&oldest);
        }
        self.set.insert(digest.clone());
        self.order.push_back(digest.clone());
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        debug_assert_eq!(self.set.len(), self.order.len());
        self.set.len()
    }
}

/// Stateful S3/R2/COS mirror and presigner for gateway artifacts.
pub struct S3Offload {
    config: S3OffloadConfig,
    credentials: S3Credentials,
    artifacts_root: PathBuf,
    mirrored: Mutex<MirroredCache>,
    #[cfg(test)]
    allow_http_loopback: bool,
}

impl fmt::Debug for S3Offload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Offload")
            .field("config", &self.config)
            .field("credentials", &self.credentials)
            .field("artifacts_root", &self.artifacts_root)
            .finish_non_exhaustive()
    }
}

impl S3Offload {
    /// Construct a new offload client for `config`, `credentials`, and local `artifacts_root`.
    pub fn new(
        config: S3OffloadConfig,
        credentials: S3Credentials,
        artifacts_root: PathBuf,
    ) -> Self {
        Self {
            config,
            credentials,
            artifacts_root,
            mirrored: Mutex::new(MirroredCache::with_capacity(MAX_MIRRORED_CACHE)),
            #[cfg(test)]
            allow_http_loopback: false,
        }
    }

    /// Construct a test-only client permitting plain `http://127.0.0.1` or `http://[::1]`
    /// endpoints for local loopback HTTP server verification.
    #[cfg(test)]
    pub fn new_for_loopback_test(
        endpoint_url: &str,
        bucket: &str,
        min_bytes: u64,
        credentials: S3Credentials,
        artifacts_root: PathBuf,
    ) -> Result<Self, String> {
        let (endpoint, host) = parse_endpoint(endpoint_url, true)?;
        let addr_ok = host.starts_with("127.0.0.1:")
            || host == "127.0.0.1"
            || host.starts_with("[::1]:")
            || host == "[::1]";
        if !addr_ok {
            return Err("loopback test endpoint must be 127.0.0.1 or [::1]".to_string());
        }
        if !is_valid_bucket(bucket) {
            return Err("invalid test bucket".to_string());
        }
        Ok(Self {
            config: S3OffloadConfig {
                endpoint,
                host,
                bucket: bucket.to_string(),
                region: DEFAULT_S3_REGION.to_string(),
                prefix: "art/".to_string(),
                presign_ttl_secs: DEFAULT_S3_PRESIGN_TTL_SECS,
                min_bytes,
                credentials_file: PathBuf::from("/dev/null"),
            },
            credentials,
            artifacts_root,
            mirrored: Mutex::new(MirroredCache::with_capacity(MAX_MIRRORED_CACHE)),
            allow_http_loopback: true,
        })
    }

    /// The validated configuration in force.
    pub fn config(&self) -> &S3OffloadConfig {
        &self.config
    }

    /// Bucket-relative object key (`<prefix><algo>/<shard>/<hex>`) for `digest`.
    pub fn object_key(&self, digest: &Digest) -> String {
        format!(
            "{}{}/{}/{}",
            self.config.prefix,
            digest.algo().name(),
            digest.shard(),
            digest.hex()
        )
    }

    /// Path-style raw URI path (`/<bucket>/<object_key>`) for `digest`.
    fn raw_path(&self, digest: &Digest) -> String {
        format!("/{}/{}", self.config.bucket, self.object_key(digest))
    }

    /// Generate a SigV4 presigned `GET` URL for `digest`, clamping `ttl_secs`
    /// to `MIN_S3_PRESIGN_TTL_SECS..=self.config.presign_ttl_secs`.
    pub fn presign_get(&self, digest: &Digest, now_unix_secs: u64, ttl_secs: u64) -> String {
        let clamped_ttl = ttl_secs.clamp(MIN_S3_PRESIGN_TTL_SECS, self.config.presign_ttl_secs);
        let raw_path = self.raw_path(digest);
        presign_url_raw(
            &self.config.endpoint,
            &self.config.host,
            &self.config.region,
            S3_SERVICE,
            &self.credentials.access_key_id,
            &self.credentials.secret_access_key,
            &raw_path,
            now_unix_secs,
            clamped_ttl,
        )
    }

    /// Compute SigV4 request headers (`x-amz-date`, `x-amz-content-sha256`,
    /// `Authorization`) for a `HEAD` or `PUT` against `digest`.
    pub fn sign_headers(
        &self,
        method: &str,
        digest: &Digest,
        payload_sha256: &str,
        now_unix_secs: u64,
    ) -> Vec<(String, String)> {
        let raw_path = self.raw_path(digest);
        sign_headers_raw(
            method,
            &self.config.host,
            &self.config.region,
            S3_SERVICE,
            &self.credentials.access_key_id,
            &self.credentials.secret_access_key,
            &raw_path,
            "",
            &[],
            payload_sha256,
            now_unix_secs,
        )
    }

    /// True if `digest` is known mirrored in the bounded in-memory cache or
    /// via a regular non-symlink `<artifact>.s3` sidecar marker (populating
    /// the cache on hit, so a digest evicted from the cache recovers here).
    pub fn has_mirrored(&self, digest: &Digest) -> bool {
        {
            let guard = self
                .mirrored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.contains(digest) {
                return true;
            }
        }
        let local_path = artifacts::artifact_path(&self.artifacts_root, digest);
        if marker_exists(&marker_path_for(&local_path)) {
            let mut guard = self
                .mirrored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.insert(digest);
            return true;
        }
        false
    }

    /// Mirror `local_path` (already verified as `digest` of length `len`) to S3
    /// when `len >= min_bytes`.
    ///
    /// Returns `Ok(false)` when skipped due to size threshold, `Ok(true)` when
    /// already mirrored or successfully uploaded/confirmed via `HEAD`+`PUT`.
    pub fn mirror_put(&self, digest: &Digest, local_path: &Path, len: u64) -> Result<bool, String> {
        if len < self.config.min_bytes {
            return Ok(false);
        }
        if self.has_mirrored(digest) {
            return Ok(true);
        }
        let marker = marker_path_for(local_path);
        if marker_exists(&marker) {
            self.record_mirrored(digest);
            return Ok(true);
        }

        let now_secs = current_unix_secs();
        let url = format!(
            "{}{}",
            self.config.endpoint,
            uri_encode(&self.raw_path(digest), false)
        );
        let head_headers = self.sign_headers("HEAD", digest, EMPTY_SHA256, now_secs);
        let head_status = self.run_curl_head(&url, &head_headers)?;
        if matches!(head_status, 200 | 204) {
            write_marker_atomic(&marker)?;
            self.record_mirrored(digest);
            return Ok(true);
        }
        if !matches!(head_status, 403 | 404) {
            return Err(format!("S3 HEAD {digest} returned HTTP {head_status}"));
        }

        let put_now = current_unix_secs();
        let put_headers = self.sign_headers("PUT", digest, digest.hex(), put_now);
        let put_status = self.run_curl_put(&url, local_path, &put_headers)?;
        if !matches!(put_status, 200 | 201 | 204) {
            return Err(format!("S3 PUT {digest} returned HTTP {put_status}"));
        }
        write_marker_atomic(&marker)?;
        self.record_mirrored(digest);
        Ok(true)
    }

    fn record_mirrored(&self, digest: &Digest) {
        let mut guard = self
            .mirrored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(digest);
    }

    #[cfg(test)]
    const fn allow_http(&self) -> bool {
        self.allow_http_loopback
    }

    #[cfg(not(test))]
    const fn allow_http(&self) -> bool {
        let _ = self;
        false
    }

    fn run_curl_head(&self, url: &str, headers: &[(String, String)]) -> Result<u16, String> {
        let cfg = self.build_curl_config(url, None, headers)?;
        run_curl_with_config(&cfg)
    }

    fn run_curl_put(
        &self,
        url: &str,
        local_path: &Path,
        headers: &[(String, String)],
    ) -> Result<u16, String> {
        let cfg = self.build_curl_config(url, Some(local_path), headers)?;
        run_curl_with_config(&cfg)
    }

    fn build_curl_config(
        &self,
        url: &str,
        upload_path: Option<&Path>,
        headers: &[(String, String)],
    ) -> Result<Zeroizing<String>, String> {
        let mut cfg = Zeroizing::new(String::with_capacity(512));
        cfg.push_str("silent\nshow-error\n");
        if !self.allow_http() {
            cfg.push_str("proto = \"=https\"\n");
        }
        let _ = writeln!(cfg, "url = \"{}\"", escape_curl_value(url)?);
        let _ = writeln!(
            cfg,
            "header = \"{}\"",
            escape_curl_value(&format!("Host: {}", self.config.host))?
        );
        for (name, value) in headers {
            let _ = writeln!(
                cfg,
                "header = \"{}\"",
                escape_curl_value(&format!("{name}: {value}"))?
            );
        }
        if let Some(path) = upload_path {
            let path_str = path
                .to_str()
                .ok_or_else(|| "artifact path is not valid UTF-8".to_string())?;
            cfg.push_str("request = \"PUT\"\n");
            let _ = writeln!(cfg, "upload-file = \"{}\"", escape_curl_value(path_str)?);
            cfg.push_str("header = \"Expect:\"\n");
            cfg.push_str("connect-timeout = 10\nmax-time = 600\n");
        } else {
            cfg.push_str("head\n");
            cfg.push_str("connect-timeout = 10\nmax-time = 20\n");
        }
        cfg.push_str("output = \"/dev/null\"\nwrite-out = \"%{http_code}\"\n");
        Ok(cfg)
    }
}

fn run_curl_with_config(cfg: &Zeroizing<String>) -> Result<u16, String> {
    let mut child = Command::new("curl")
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("spawn curl: {error}"))?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(error) = stdin.write_all(cfg.as_bytes())
    {
        let _ = child.wait();
        return Err(format!("write curl config: {error}"));
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait curl: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("curl exited with status {}", output.status)
        } else {
            format!("curl failed ({}): {detail}", output.status)
        });
    }
    let code_str = std::str::from_utf8(&output.stdout)
        .map_err(|_| "curl returned non-UTF-8 status".to_string())?
        .trim();
    code_str
        .parse::<u16>()
        .map_err(|_| format!("unexpected curl status output: {code_str:?}"))
}

fn escape_curl_value(raw: &str) -> Result<String, String> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("curl config value contains control characters".to_string());
    }
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    Ok(out)
}

fn marker_path_for(local_path: &Path) -> PathBuf {
    let mut os = local_path.as_os_str().to_os_string();
    os.push(".s3");
    PathBuf::from(os)
}

fn marker_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
}

fn write_marker_atomic(marker_path: &Path) -> Result<(), String> {
    let parent = marker_path
        .parent()
        .ok_or_else(|| "marker path missing parent".to_string())?;
    let name = marker_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "marker path invalid filename".to_string())?;
    let seq = MARKER_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let flags =
        (OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC)
            .bits()
            .cast_signed();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(flags)
        .open(&tmp_path)
        .map_err(|error| format!("create marker temp: {error}"))?;
    if let Err(error) = file.write_all(b"1\n").and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write marker temp: {error}"));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&tmp_path, marker_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("rename marker: {error}"));
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure SigV4 presign helper taking explicit AWS vector fields"
)]
fn presign_url_raw(
    endpoint: &str,
    host: &str,
    region: &str,
    service: &str,
    access_key_id: &str,
    secret_access_key: &str,
    raw_path: &str,
    now_unix_secs: u64,
    ttl_secs: u64,
) -> String {
    let (date_stamp, amz_date) = format_utc(now_unix_secs);
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let canonical_uri = uri_encode(raw_path, false);

    let mut params = vec![
        ("X-Amz-Algorithm".to_string(), AWS4_ALGO.to_string()),
        (
            "X-Amz-Credential".to_string(),
            format!("{access_key_id}/{credential_scope}"),
        ),
        ("X-Amz-Date".to_string(), amz_date.clone()),
        ("X-Amz-Expires".to_string(), ttl_secs.to_string()),
        ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
    ];
    let canonical_query = canonical_query_string(&mut params);
    let canonical_headers = format!("host:{host}\n");
    let canonical_request = format!(
        "GET\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\nhost\nUNSIGNED-PAYLOAD"
    );
    let request_hash = sha256_hex(canonical_request.as_bytes());
    let string_to_sign = format!("{AWS4_ALGO}\n{amz_date}\n{credential_scope}\n{request_hash}");
    let signing_key = derive_signing_key(secret_access_key, &date_stamp, region, service);
    let signature = hex_lower(&hmac_sha256(&*signing_key, string_to_sign.as_bytes()));
    format!("{endpoint}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}")
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure SigV4 header-signing helper taking explicit AWS vector fields"
)]
fn sign_headers_raw(
    method: &str,
    host: &str,
    region: &str,
    service: &str,
    access_key_id: &str,
    secret_access_key: &str,
    raw_path: &str,
    raw_query: &str,
    extra_headers: &[(&str, &str)],
    payload_sha256: &str,
    now_unix_secs: u64,
) -> Vec<(String, String)> {
    let (date_stamp, amz_date) = format_utc(now_unix_secs);
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let canonical_uri = uri_encode(raw_path, false);

    let mut query_pairs: Vec<(String, String)> = if raw_query.is_empty() {
        Vec::new()
    } else {
        raw_query
            .split('&')
            .filter(|part| !part.is_empty())
            .map(|part| match part.split_once('=') {
                Some((k, v)) => (k.to_string(), v.to_string()),
                None => (part.to_string(), String::new()),
            })
            .collect()
    };
    let canonical_query = canonical_query_string(&mut query_pairs);

    let mut headers: Vec<(String, String)> = Vec::with_capacity(3 + extra_headers.len());
    headers.push(("host".to_string(), host.to_string()));
    headers.push((
        "x-amz-content-sha256".to_string(),
        payload_sha256.to_string(),
    ));
    headers.push(("x-amz-date".to_string(), amz_date.clone()));
    for (k, v) in extra_headers {
        headers.push((k.trim().to_ascii_lowercase(), normalize_header_value(v)));
    }
    headers.sort_by(|a, b| a.0.cmp(&b.0));

    let mut canonical_headers = String::new();
    let mut signed_headers = String::new();
    for (idx, (k, v)) in headers.iter().enumerate() {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        if idx > 0 {
            signed_headers.push(';');
        }
        signed_headers.push_str(k);
    }

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256}"
    );
    let request_hash = sha256_hex(canonical_request.as_bytes());
    let string_to_sign = format!("{AWS4_ALGO}\n{amz_date}\n{credential_scope}\n{request_hash}");
    let signing_key = derive_signing_key(secret_access_key, &date_stamp, region, service);
    let signature = hex_lower(&hmac_sha256(&*signing_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "{AWS4_ALGO} Credential={access_key_id}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    vec![
        ("x-amz-date".to_string(), amz_date),
        (
            "x-amz-content-sha256".to_string(),
            payload_sha256.to_string(),
        ),
        ("Authorization".to_string(), authorization),
    ]
}

fn canonical_query_string(params: &mut Vec<(String, String)>) -> String {
    let mut encoded: Vec<(String, String)> = params
        .drain(..)
        .map(|(k, v)| (uri_encode(&k, true), uri_encode(&v, true)))
        .collect();
    encoded.sort();
    let mut out = String::new();
    for (idx, (k, v)) in encoded.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(k);
        out.push('=');
        out.push_str(v);
    }
    out
}

fn normalize_header_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_space = false;
    for ch in raw.trim().chars() {
        if ch == ' ' || ch == '\t' {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out
}

/// Strict RFC-3986 percent encoding (encode `/` when `encode_slash` is true).
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (*byte == b'/' && !encode_slash)
        {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn derive_signing_key(
    secret: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> Zeroizing<[u8; 32]> {
    let k_secret = Zeroizing::new(format!("AWS4{secret}"));
    let k_date = Zeroizing::new(hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes()));
    let k_region = Zeroizing::new(hmac_sha256(&*k_date, region.as_bytes()));
    let k_service = Zeroizing::new(hmac_sha256(&*k_region, service.as_bytes()));
    Zeroizing::new(hmac_sha256(&*k_service, b"aws4_request"))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&signing_key, data);
    let mut out = [0_u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

fn sha256_hex(data: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(data).into();
    hex_lower(&digest)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn format_utc(unix_secs: u64) -> (String, String) {
    let days = i64::try_from(unix_secs / 86_400).unwrap_or(i64::MAX / 2);
    let secs_of_day = unix_secs % 86_400;
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)).clamp(1970, 9999);

    let date_stamp = format!("{year:04}{m:02}{d:02}");
    let amz_date = format!("{date_stamp}T{hh:02}{mm:02}{ss:02}Z");
    (date_stamp, amz_date)
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn parse_endpoint(raw: &str, allow_http: bool) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!(
            "{ENV_S3_ENDPOINT} contains whitespace or control chars"
        ));
    }
    let (scheme, default_port, rest) = if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https", 443_u16, rest)
    } else if allow_http && let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", 80_u16, rest)
    } else {
        return Err(format!("{ENV_S3_ENDPOINT} must start with https://"));
    };
    if rest.contains(['@', '?', '#']) {
        return Err(format!(
            "{ENV_S3_ENDPOINT} must not contain userinfo, query, or fragment"
        ));
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') {
        return Err(format!(
            "{ENV_S3_ENDPOINT} must be https://<host>[:<port>] with no path"
        ));
    }
    let (host_lower, port) = split_authority(authority)?;
    let normalized_host = match port {
        Some(p) if p != default_port => format!("{host_lower}:{p}"),
        _ => host_lower,
    };
    let normalized_endpoint = format!("{scheme}://{normalized_host}");
    Ok((normalized_endpoint, normalized_host))
}

fn split_authority(authority: &str) -> Result<(String, Option<u16>), String> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inner, tail)) = after_open.split_once(']') else {
            return Err(format!("{ENV_S3_ENDPOINT} has malformed IPv6 host"));
        };
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return Err(format!("{ENV_S3_ENDPOINT} has invalid IPv6 host"));
        }
        let port = if tail.is_empty() {
            None
        } else if let Some(port_str) = tail.strip_prefix(':') {
            Some(parse_port(port_str)?)
        } else {
            return Err(format!("{ENV_S3_ENDPOINT} has invalid host suffix"));
        };
        return Ok((format!("[{}]", inner.to_ascii_lowercase()), port));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(parse_port(p)?)),
        None => (authority, None),
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(format!("{ENV_S3_ENDPOINT} has invalid host"));
    }
    Ok((host.to_ascii_lowercase(), port))
}

fn parse_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{ENV_S3_ENDPOINT} has invalid port"));
    }
    raw.parse::<u16>()
        .ok()
        .filter(|port| *port >= 1)
        .ok_or_else(|| format!("{ENV_S3_ENDPOINT} port must be 1..=65535"))
}

fn is_valid_bucket(bucket: &str) -> bool {
    let bytes = bucket.as_bytes();
    let is_alnum_lower = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (3..=63).contains(&bytes.len())
        && is_alnum_lower(bytes[0])
        && is_alnum_lower(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|b| is_alnum_lower(*b) || *b == b'.' || *b == b'-')
        && !bucket.contains("..")
}

fn is_valid_region(region: &str) -> bool {
    (1..=64).contains(&region.len())
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn normalize_prefix(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || trimmed.contains(['?', '#', '\\'])
        || trimmed.contains("..")
        || trimmed.contains("//")
    {
        return Err(format!("{ENV_S3_PREFIX} contains invalid characters"));
    }
    let stripped = trimmed.trim_matches('/');
    if stripped.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{stripped}/"))
    }
}

fn strip_matching_quotes(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn validate_cred_value(name: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("S3 credential {name} is empty"));
    }
    if value
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || !b.is_ascii())
    {
        return Err(format!(
            "S3 credential {name} contains whitespace, control, or non-ASCII bytes"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead as _, BufReader};
    use std::net::TcpListener;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("spawn-gw-s3-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn rfc3986_uri_encoding_matches_aws_rules() {
        assert_eq!(uri_encode("AZaz09-_.~", true), "AZaz09-_.~");
        assert_eq!(
            uri_encode("/a/b$c d+e/你好", false),
            "/a/b%24c%20d%2Be/%E4%BD%A0%E5%A5%BD"
        );
        assert_eq!(
            uri_encode("20130524/us-east-1/s3", true),
            "20130524%2Fus-east-1%2Fs3"
        );
    }

    /// Official AWS S3 Signature Version 4 test vectors:
    /// 1. GET Object using query parameters (presigned URL)
    /// 2. GET Object using Authorization header
    /// 3. PUT Object using Authorization header
    #[test]
    fn official_aws_sigv4_reference_vectors() {
        const AK: &str = "AKIAIOSFODNN7EXAMPLE";
        const SK: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        // 2013-05-24T00:00:00Z
        const TS: u64 = 1_369_353_600;
        let (date_stamp, amz_date) = format_utc(TS);
        assert_eq!(date_stamp, "20130524");
        assert_eq!(amz_date, "20130524T000000Z");

        // Vector 1: Presigned GET
        let presigned = presign_url_raw(
            "https://examplebucket.s3.amazonaws.com",
            "examplebucket.s3.amazonaws.com",
            "us-east-1",
            "s3",
            AK,
            SK,
            "/test.txt",
            TS,
            86_400,
        );
        assert_eq!(
            presigned,
            "https://examplebucket.s3.amazonaws.com/test.txt?\
             X-Amz-Algorithm=AWS4-HMAC-SHA256&\
             X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request&\
             X-Amz-Date=20130524T000000Z&\
             X-Amz-Expires=86400&\
             X-Amz-SignedHeaders=host&\
             X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );

        // Vector 2: Header-signed GET with Range
        let get_headers = sign_headers_raw(
            "GET",
            "examplebucket.s3.amazonaws.com",
            "us-east-1",
            "s3",
            AK,
            SK,
            "/test.txt",
            "",
            &[("Range", "bytes=0-9")],
            EMPTY_SHA256,
            TS,
        );
        let auth_get = get_headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .expect("auth")
            .1
            .as_str();
        assert_eq!(
            auth_get,
            "AWS4-HMAC-SHA256 \
             Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );

        // Vector 3: Header-signed PUT with special char '$' and payload hash
        let payload_sha = sha256_hex(b"Welcome to Amazon S3.");
        assert_eq!(
            payload_sha,
            "44ce7dd67c959e0d3524ffac1771dfbba87d2b6b4b4e99e42034a8b803f8b072"
        );
        let put_headers = sign_headers_raw(
            "PUT",
            "examplebucket.s3.amazonaws.com",
            "us-east-1",
            "s3",
            AK,
            SK,
            "/test$file.text",
            "",
            &[
                ("Date", "Fri, 24 May 2013 00:00:00 GMT"),
                ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ],
            &payload_sha,
            TS,
        );
        let auth_put = put_headers
            .iter()
            .find(|(k, _)| k == "Authorization")
            .expect("auth")
            .1
            .as_str();
        assert_eq!(
            auth_put,
            "AWS4-HMAC-SHA256 \
             Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=date;host;x-amz-content-sha256;x-amz-date;x-amz-storage-class, \
             Signature=98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn presign_get_builds_path_style_url_and_clamps_ttl() {
        let dir = scratch_dir("presign");
        let creds = S3Credentials::from_parts("AKIDTEST", "SECRETTEST").unwrap();
        let cfg = S3OffloadConfig::from_env(&env_map(&[
            (
                ENV_S3_ENDPOINT,
                "https://acct.r2.cloudflarestorage.com:443/",
            ),
            (ENV_S3_BUCKET, "spawn-artifacts"),
            (ENV_S3_PREFIX, "/node-cache/blobs"),
            (ENV_S3_PRESIGN_TTL_SECS, "9999"),
            (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.endpoint, "https://acct.r2.cloudflarestorage.com");
        assert_eq!(cfg.host, "acct.r2.cloudflarestorage.com");
        assert_eq!(cfg.region, DEFAULT_S3_REGION);
        assert_eq!(cfg.prefix, "node-cache/blobs/");
        assert_eq!(cfg.presign_ttl_secs, MAX_S3_PRESIGN_TTL_SECS);
        assert_eq!(cfg.min_bytes, DEFAULT_S3_MIN_BYTES);

        let offload = S3Offload::new(cfg, creds, dir.clone());
        let digest = spawn_cas::sha256_of(b"artifact-bytes");
        let url_low = offload.presign_get(&digest, 1_700_000_000, 5);
        assert!(
            url_low.starts_with(&format!(
                "https://acct.r2.cloudflarestorage.com/spawn-artifacts/node-cache/blobs/sha256/{}/{}?",
                digest.shard(),
                digest.hex()
            )),
            "{url_low}"
        );
        assert!(url_low.contains("X-Amz-Expires=60&"), "{url_low}");
        let url_high = offload.presign_get(&digest, 1_700_000_000, 10_000);
        assert!(url_high.contains("X-Amz-Expires=3600&"), "{url_high}");
        assert!(url_high.contains("X-Amz-SignedHeaders=host&"), "{url_high}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_none_when_unset_and_fail_closed_on_partial_or_bad_inputs() {
        assert_eq!(S3OffloadConfig::from_env(&env_map(&[])).unwrap(), None);

        let bad_cases: &[&[(&str, &str)]] = &[
            &[(ENV_S3_ENDPOINT, "https://s3.example.com")],
            &[(ENV_S3_BUCKET, "my-bucket")],
            &[(ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds")],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com"),
                (ENV_S3_BUCKET, "my-bucket"),
            ],
            &[
                (ENV_S3_ENDPOINT, "http://s3.example.com"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://user:pw@s3.example.com"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com?q=1"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com#frag"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com/subpath"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com"),
                (ENV_S3_BUCKET, "Bad_Bucket"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_CREDENTIALS_FILE, "relative/s3.creds"),
            ],
            &[
                (ENV_S3_ENDPOINT, "https://s3.example.com"),
                (ENV_S3_BUCKET, "my-bucket"),
                (ENV_S3_MIN_BYTES, "not-a-number"),
                (ENV_S3_CREDENTIALS_FILE, "/etc/spawn/s3.creds"),
            ],
        ];
        for pairs in bad_cases {
            assert!(
                S3OffloadConfig::from_env(&env_map(pairs)).is_err(),
                "expected partial/invalid config failure for {pairs:?}"
            );
        }
    }

    #[test]
    fn credentials_load_precedence_zeroizing_and_fail_closed_checks() {
        let dir = scratch_dir("creds");
        let cred_dir = dir.join("keep-creds");
        std::fs::create_dir_all(&cred_dir).unwrap();
        let keep_file = cred_dir.join(CREDENTIAL_S3_FILE);
        let fallback_file = dir.join("fallback.creds");

        let keep_secret = "KEEP_SECRET_KEY_VALUE_999";
        std::fs::write(
            &keep_file,
            format!("# keep s3\nACCESS_KEY_ID=\"KEEP_AKID\"\nSECRET_ACCESS_KEY={keep_secret}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&keep_file, std::fs::Permissions::from_mode(0o400)).unwrap();

        std::fs::write(
            &fallback_file,
            "ACCESS_KEY_ID=FALLBACK_AKID\nSECRET_ACCESS_KEY=FALLBACK_SECRET\n",
        )
        .unwrap();
        std::fs::set_permissions(&fallback_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Keep credential file takes precedence over ENV_S3_CREDENTIALS_FILE.
        let cfg = S3OffloadConfig::from_env(&env_map(&[
            (ENV_CREDENTIALS_DIRECTORY, &cred_dir.to_string_lossy()),
            (ENV_S3_ENDPOINT, "https://s3.example.com"),
            (ENV_S3_BUCKET, "spawn-art"),
            (ENV_S3_CREDENTIALS_FILE, &fallback_file.to_string_lossy()),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.credentials_file, keep_file);

        let loaded = S3Credentials::load(&cfg.credentials_file).unwrap();
        assert_eq!(&*loaded.access_key_id, "KEEP_AKID");
        assert_eq!(&*loaded.secret_access_key, keep_secret);
        let debug_str = format!("{loaded:?}");
        assert!(!debug_str.contains("KEEP_AKID"));
        assert!(!debug_str.contains(keep_secret));

        // Bad permissions (0644) fail closed without leaking secrets.
        std::fs::set_permissions(&keep_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = S3Credentials::load(&keep_file).unwrap_err();
        assert!(err.contains("0400 or 0600"), "{err}");
        assert!(!err.contains(keep_secret));

        // Missing key fails closed.
        std::fs::set_permissions(&keep_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&keep_file, "ACCESS_KEY_ID=ONLY_ID\n").unwrap();
        assert!(S3Credentials::load(&keep_file).is_err());

        // Symlink fails closed.
        let link_path = dir.join("sym.creds");
        std::os::unix::fs::symlink(&fallback_file, &link_path).unwrap();
        assert!(S3Credentials::load(&link_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Debug)]
    struct RecordedReq {
        method: String,
        target: String,
        auth: String,
        sha_hdr: String,
        body: Vec<u8>,
    }

    fn spawn_mock_s3_server(
        listener: TcpListener,
        responses: &'static [(u16, &'static str)],
        requests: std::sync::Arc<Mutex<Vec<RecordedReq>>>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for &(status, reason) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let target = parts.next().unwrap_or("").to_string();
                let mut content_len = 0_usize;
                let mut auth = String::new();
                let mut sha_hdr = String::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((name, val)) = trimmed.split_once(':') {
                        let lower = name.trim().to_ascii_lowercase();
                        if lower == "content-length" {
                            content_len = val.trim().parse().unwrap_or(0);
                        } else if lower == "authorization" {
                            auth = val.trim().to_string();
                        } else if lower == "x-amz-content-sha256" {
                            sha_hdr = val.trim().to_string();
                        }
                    }
                }
                let mut body = vec![0_u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body).unwrap();
                }
                requests.lock().unwrap().push(RecordedReq {
                    method,
                    target,
                    auth,
                    sha_hdr,
                    body,
                });
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        })
    }

    fn assert_recorded_s3_requests(recorded: &[RecordedReq], digest: &Digest, payload: &[u8]) {
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[0].method, "HEAD");
        assert_eq!(recorded[0].sha_hdr, EMPTY_SHA256);
        assert!(
            recorded[0]
                .auth
                .starts_with("AWS4-HMAC-SHA256 Credential=AKIDLOOP/")
        );
        assert_eq!(recorded[1].method, "PUT");
        assert_eq!(
            recorded[1].target,
            format!(
                "/test-bucket/art/sha256/{}/{}",
                digest.shard(),
                digest.hex()
            )
        );
        assert_eq!(recorded[1].sha_hdr, digest.hex());
        assert_eq!(recorded[1].body, payload);
        assert_eq!(recorded[2].method, "HEAD");
        assert_eq!(recorded[3].method, "HEAD");
    }

    #[test]
    fn mirror_put_loopback_head_put_markers_and_cache() {
        let dir = scratch_dir("loopback");
        let art_root = dir.join("artifacts");
        let payload = b"deterministic-gzip-pack-payload-12345";
        let len = payload.len() as u64;
        let digest = spawn_cas::sha256_of(payload);
        let local_path = artifacts::artifact_path(&art_root, &digest);
        std::fs::create_dir_all(local_path.parent().unwrap()).unwrap();
        std::fs::write(&local_path, payload).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(Mutex::new(Vec::<RecordedReq>::new()));
        let server = spawn_mock_s3_server(
            listener,
            &[
                (404, "Not Found"),
                (200, "OK"),
                (200, "OK"),
                (500, "Internal Server Error"),
            ],
            std::sync::Arc::clone(&requests),
        );

        let creds = S3Credentials::from_parts("AKIDLOOP", "SECRETLOOP").unwrap();
        let make = |min_bytes| {
            S3Offload::new_for_loopback_test(
                &endpoint,
                "test-bucket",
                min_bytes,
                creds.clone(),
                art_root.clone(),
            )
            .unwrap()
        };

        // Below min_bytes -> Ok(false), zero network calls.
        let high_min = make(1024);
        assert!(!high_min.mirror_put(&digest, &local_path, len).unwrap());
        assert!(!high_min.has_mirrored(&digest));
        assert_eq!(requests.lock().unwrap().len(), 0);

        // Above min_bytes -> HEAD (404) + PUT (200), creates .s3 marker.
        let offload = make(10);
        assert!(offload.mirror_put(&digest, &local_path, len).unwrap());
        assert!(offload.has_mirrored(&digest));
        let marker = marker_path_for(&local_path);
        assert!(marker_exists(&marker));

        // Second call -> in-memory cache hit; fresh instance -> marker hit (0 new requests).
        assert!(offload.mirror_put(&digest, &local_path, len).unwrap());
        let fresh = make(10);
        assert!(fresh.has_mirrored(&digest));
        assert!(fresh.mirror_put(&digest, &local_path, len).unwrap());
        assert_eq!(requests.lock().unwrap().len(), 2);

        // Delete marker + fresh instance -> HEAD returns 200, skips PUT, recreates marker.
        std::fs::remove_file(&marker).unwrap();
        let rehead = make(10);
        assert!(!rehead.has_mirrored(&digest));
        assert!(rehead.mirror_put(&digest, &local_path, len).unwrap());
        assert!(marker_exists(&marker));
        assert_eq!(requests.lock().unwrap().len(), 3);

        // Delete marker + fresh instance -> HEAD returns 500 -> Err, no marker created.
        std::fs::remove_file(&marker).unwrap();
        assert!(make(10).mirror_put(&digest, &local_path, len).is_err());
        assert!(!marker_exists(&marker));

        server.join().unwrap();
        assert_recorded_s3_requests(&requests.lock().unwrap(), &digest, payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mirrored_cache_stays_bounded_and_evicts_oldest_first() {
        assert_eq!(MAX_MIRRORED_CACHE, 16_384);
        let digest = |i: usize| spawn_cas::sha256_of(format!("mirrored-{i}").as_bytes());

        let mut cache = MirroredCache::with_capacity(4);
        for i in 0..4 {
            cache.insert(&digest(i));
        }
        assert_eq!(cache.len(), 4);
        // Re-inserting a present digest neither grows nor reorders.
        cache.insert(&digest(0));
        assert_eq!(cache.len(), 4);
        // Each new digest evicts exactly the oldest one.
        cache.insert(&digest(4));
        assert_eq!(cache.len(), 4);
        assert!(!cache.contains(&digest(0)));
        assert!((1..=4).all(|i| cache.contains(&digest(i))));
        for i in 5..100 {
            cache.insert(&digest(i));
            assert_eq!(cache.len(), 4);
        }
        assert!((96..100).all(|i| cache.contains(&digest(i))));
        assert!(!cache.contains(&digest(95)));

        // Zero capacity caches nothing (disk sidecar remains authoritative).
        let mut none = MirroredCache::with_capacity(0);
        none.insert(&digest(1));
        assert_eq!(none.len(), 0);

        // The production cap holds under far more inserts than it admits.
        let mut prod = MirroredCache::with_capacity(MAX_MIRRORED_CACHE);
        for i in 0..MAX_MIRRORED_CACHE + 1_000 {
            prod.insert(&digest(i));
        }
        assert_eq!(prod.len(), MAX_MIRRORED_CACHE);
        assert!(!prod.contains(&digest(999)));
        assert!(prod.contains(&digest(1_000)));
    }

    #[test]
    fn has_mirrored_recovers_evicted_digest_from_s3_sidecar() {
        let dir = scratch_dir("mirrored-evict");
        let art_root = dir.join("artifacts");
        let creds = S3Credentials::from_parts("AKIDLOOP", "SECRETLOOP").unwrap();
        let offload = S3Offload::new_for_loopback_test(
            "http://127.0.0.1:9",
            "test-bucket",
            1,
            creds,
            art_root.clone(),
        )
        .unwrap();
        // Shrink the cache so eviction is cheap to exercise.
        *offload.mirrored.lock().unwrap() = MirroredCache::with_capacity(2);

        let digests: Vec<Digest> = (0..3)
            .map(|i| spawn_cas::sha256_of(format!("sidecar-{i}").as_bytes()))
            .collect();
        for digest in &digests {
            let local = artifacts::artifact_path(&art_root, digest);
            std::fs::create_dir_all(local.parent().unwrap()).unwrap();
            write_marker_atomic(&marker_path_for(&local)).unwrap();
        }
        // Without a sidecar the digest is not mirrored and is not cached.
        let unmarked = spawn_cas::sha256_of(b"sidecar-absent");
        assert!(!offload.has_mirrored(&unmarked));
        assert_eq!(offload.mirrored.lock().unwrap().len(), 0);

        // Sidecar hits populate the cache; the third evicts the first.
        for digest in &digests {
            assert!(offload.has_mirrored(digest));
        }
        {
            let cache = offload.mirrored.lock().unwrap();
            assert_eq!(cache.len(), 2);
            assert!(!cache.contains(&digests[0]));
            assert!(cache.contains(&digests[1]) && cache.contains(&digests[2]));
        }

        // The evicted digest is still reported mirrored via its sidecar and
        // re-enters the cache (evicting the next oldest), staying bounded.
        assert!(offload.has_mirrored(&digests[0]));
        {
            let cache = offload.mirrored.lock().unwrap();
            assert_eq!(cache.len(), 2);
            assert!(cache.contains(&digests[0]));
            assert!(!cache.contains(&digests[1]));
        }
        // mirror_put on an evicted-but-marked digest short-circuits to
        // Ok(true) with no network call (the endpoint is a closed port).
        let local1 = artifacts::artifact_path(&art_root, &digests[1]);
        assert!(offload.mirror_put(&digests[1], &local1, 100).unwrap());
        assert!(offload.mirrored.lock().unwrap().contains(&digests[1]));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
