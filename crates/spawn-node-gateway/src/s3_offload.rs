//! Opt-in S3 / Cloudflare R2 / Tencent COS artifact offload via pure-Rust AWS
//! SigV4 signing and `curl --config -` stdin transport.

use std::collections::{HashSet, VecDeque};
use std::fmt::{self, Write as _};
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::OFlags;
use spawn_cas::Digest;
use spawn_node_proto::codec::EMPTY_SHA256;
use spawn_node_proto::sigv4::{SigV4, uri_encode};
use zeroize::Zeroizing;

use crate::artifacts;
use crate::config::{ENV_CREDENTIALS_DIRECTORY, read_strict_secret_file};

/// S3-compatible HTTPS endpoint (`https://host[:port]`).
pub const ENV_S3_ENDPOINT: &str = "SPAWN_NODE_ARTIFACTS_S3_ENDPOINT";
/// Destination S3/R2/COS bucket name.
pub const ENV_S3_BUCKET: &str = "SPAWN_NODE_ARTIFACTS_S3_BUCKET";
/// SigV4 signing region override (default `auto`).
pub const ENV_S3_REGION: &str = "SPAWN_NODE_ARTIFACTS_S3_REGION";
/// Object key prefix override (default `artifacts/`).
pub const ENV_S3_PREFIX: &str = "SPAWN_NODE_ARTIFACTS_S3_PREFIX";
/// Presigned GET TTL in seconds (`60..=3600`, default `900`).
pub const ENV_S3_PRESIGN_TTL_SECS: &str = "SPAWN_NODE_ARTIFACTS_S3_PRESIGN_TTL_SECS";
/// Minimum artifact byte size to offload (default `262144`).
pub const ENV_S3_MIN_BYTES: &str = "SPAWN_NODE_ARTIFACTS_S3_MIN_BYTES";
/// Path to S3 credentials file (`ACCESS_KEY_ID` / `SECRET_ACCESS_KEY`).
pub const ENV_S3_CREDENTIALS_FILE: &str = "SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE";
/// Keep credential filename under `$CREDENTIALS_DIRECTORY`.
pub const CREDENTIAL_S3_FILE: &str = "artifacts-s3.credentials";

/// Default SigV4 signing region.
pub const DEFAULT_S3_REGION: &str = "auto";
/// Default bucket key prefix.
pub const DEFAULT_S3_PREFIX: &str = "artifacts/";
/// Default presigned GET lifetime in seconds.
pub const DEFAULT_S3_PRESIGN_TTL_SECS: u64 = 900;
/// Minimum presigned GET lifetime in seconds.
pub const MIN_S3_PRESIGN_TTL_SECS: u64 = 60;
/// Maximum presigned GET lifetime in seconds.
pub const MAX_S3_PRESIGN_TTL_SECS: u64 = 3600;
/// Default minimum artifact size eligible for S3 offload.
pub const DEFAULT_S3_MIN_BYTES: u64 = 262_144;
/// Maximum accepted credential file length in bytes.
pub const MAX_S3_CREDENTIALS_FILE: u64 = 8192;
/// Maximum digests cached in memory as already mirrored.
pub const MAX_MIRRORED_CACHE: usize = 16_384;

static MARKER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Validated opt-in configuration for S3-compatible artifact offload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3OffloadConfig {
    /// Normalized `https://<host>[:<port>]` endpoint without trailing slash.
    pub endpoint: String,
    /// Normalized lowercase HTTP `Host` header value.
    pub host: String,
    /// Target bucket name.
    pub bucket: String,
    /// SigV4 signing region.
    pub region: String,
    /// Normalized object key prefix (`""` or `<segments>/`).
    pub prefix: String,
    /// Maximum presigned GET TTL in seconds (`60..=3600`).
    pub presign_ttl_secs: u64,
    /// Minimum blob length in bytes required before mirroring.
    pub min_bytes: u64,
    /// Path to the S3 credentials file.
    pub credentials_file: PathBuf,
}

impl S3OffloadConfig {
    /// Parses S3 offload config from `env`, failing closed on partial configs.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let non_empty = |name: &str| {
            env(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let keep_path =
            non_empty(ENV_CREDENTIALS_DIRECTORY).map(|d| PathBuf::from(d).join(CREDENTIAL_S3_FILE));
        let keep_exists = match &keep_path {
            Some(path) => match std::fs::symlink_metadata(path) {
                Ok(_) => true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => false,
                Err(err) => return Err(format!("credential {CREDENTIAL_S3_FILE}: {err}")),
            },
            None => false,
        };
        let raw = [
            ENV_S3_ENDPOINT,
            ENV_S3_BUCKET,
            ENV_S3_REGION,
            ENV_S3_PREFIX,
            ENV_S3_PRESIGN_TTL_SECS,
            ENV_S3_MIN_BYTES,
            ENV_S3_CREDENTIALS_FILE,
        ]
        .map(non_empty);
        if !keep_exists && raw.iter().all(Option::is_none) {
            return Ok(None);
        }
        let [
            endpoint_raw,
            bucket_raw,
            region_raw,
            prefix_raw,
            ttl_raw,
            min_bytes_raw,
            creds_raw,
        ] = raw;
        let (endpoint, host) = parse_endpoint(
            &endpoint_raw.ok_or_else(|| format!("{ENV_S3_ENDPOINT} is not set"))?,
            false,
        )?;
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
        let parse_u64 = |val: Option<String>, name: &str, default: u64| {
            val.map_or(Ok(default), |raw| {
                raw.parse::<u64>()
                    .map_err(|_| format!("{name} must be a non-negative integer"))
            })
        };
        let presign_ttl_secs = parse_u64(
            ttl_raw,
            ENV_S3_PRESIGN_TTL_SECS,
            DEFAULT_S3_PRESIGN_TTL_SECS,
        )?
        .clamp(MIN_S3_PRESIGN_TTL_SECS, MAX_S3_PRESIGN_TTL_SECS);
        let min_bytes = parse_u64(min_bytes_raw, ENV_S3_MIN_BYTES, DEFAULT_S3_MIN_BYTES)?;
        let credentials_file = if keep_exists {
            keep_path.ok_or_else(|| format!("credential {CREDENTIAL_S3_FILE} unavailable"))?
        } else if let Some(path_str) = creds_raw {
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

    /// Names of S3 offload env vars differing between `before` and `after`.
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
            .filter_map(|(name, diff)| diff.then_some(name))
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
    /// Constructs credentials directly in memory, zeroized on drop.
    pub fn from_parts(access_key_id: &str, secret_access_key: &str) -> Result<Self, String> {
        validate_cred_value("ACCESS_KEY_ID", access_key_id)?;
        validate_cred_value("SECRET_ACCESS_KEY", secret_access_key)?;
        Ok(Self {
            access_key_id: Zeroizing::new(access_key_id.to_string()),
            secret_access_key: Zeroizing::new(secret_access_key.to_string()),
        })
    }

    /// Loads `ACCESS_KEY_ID` and `SECRET_ACCESS_KEY` from a mode-`0400`/`0600` regular file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(CREDENTIAL_S3_FILE);
        let text = read_strict_secret_file(
            path,
            &format!("S3 credentials file {label}"),
            MAX_S3_CREDENTIALS_FILE,
            true,
        )?;
        Self::parse_text(&text, label)
    }

    fn parse_text(text: &str, label: &str) -> Result<Self, String> {
        let (mut access_key, mut secret_key) = (None, None);
        for (idx, raw) in text.lines().enumerate() {
            let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                return Err(format!(
                    "S3 credentials file {label} line {} has no '='",
                    idx + 1
                ));
            };
            let (key, val) = (key.trim(), strip_matching_quotes(val.trim()));
            let slot = match key {
                "ACCESS_KEY_ID" => &mut access_key,
                "SECRET_ACCESS_KEY" => &mut secret_key,
                other => {
                    return Err(format!(
                        "S3 credentials file {label} has unknown key {other:?}"
                    ));
                }
            };
            if slot.is_some() {
                return Err(format!("S3 credentials file {label} repeats {key}"));
            }
            validate_cred_value(key, val)?;
            *slot = Some(Zeroizing::new(val.to_string()));
        }
        Ok(Self {
            access_key_id: access_key
                .ok_or_else(|| format!("S3 credentials file {label} missing ACCESS_KEY_ID"))?,
            secret_access_key: secret_key
                .ok_or_else(|| format!("S3 credentials file {label} missing SECRET_ACCESS_KEY"))?,
        })
    }
}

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
    /// Constructs a new S3 offload client.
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

    /// Test-only client permitting loopback `http://127.0.0.1` or `http://[::1]` endpoints.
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

    /// Validated configuration in force.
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

    fn raw_path(&self, digest: &Digest) -> String {
        format!("/{}/{}", self.config.bucket, self.object_key(digest))
    }

    fn signer(&self) -> SigV4<'_> {
        SigV4 {
            host: &self.config.host,
            region: &self.config.region,
            service: "s3",
            access_key_id: &self.credentials.access_key_id,
            secret_access_key: &self.credentials.secret_access_key,
        }
    }

    /// Generates a SigV4 presigned `GET` URL for `digest`.
    pub fn presign_get(&self, digest: &Digest, now_unix_secs: u64, ttl_secs: u64) -> String {
        let ttl = ttl_secs.clamp(MIN_S3_PRESIGN_TTL_SECS, self.config.presign_ttl_secs);
        self.signer().presign_url(
            &self.config.endpoint,
            &self.raw_path(digest),
            now_unix_secs,
            ttl,
        )
    }

    /// Computes SigV4 request headers (`x-amz-date`, `x-amz-content-sha256`, `Authorization`).
    pub fn sign_headers(
        &self,
        method: &str,
        digest: &Digest,
        payload_sha256: &str,
        now_unix_secs: u64,
    ) -> Vec<(String, String)> {
        self.signer().sign_headers(
            method,
            &self.raw_path(digest),
            &[],
            &[],
            payload_sha256,
            now_unix_secs,
        )
    }

    /// True if `digest` is cached mirrored or has a regular `<artifact>.s3` sidecar.
    pub fn has_mirrored(&self, digest: &Digest) -> bool {
        if crate::lock(&self.mirrored).contains(digest) {
            return true;
        }
        let local_path = artifacts::artifact_path(&self.artifacts_root, digest);
        if marker_exists(&marker_path_for(&local_path)) {
            self.record_mirrored(digest);
            return true;
        }
        false
    }

    /// Mirrors `local_path` to S3 when `len >= min_bytes` via `HEAD` + `PUT`.
    pub fn mirror_put(&self, digest: &Digest, local_path: &Path, len: u64) -> Result<bool, String> {
        if len < self.config.min_bytes {
            return Ok(false);
        }
        let marker = marker_path_for(local_path);
        if self.has_mirrored(digest) || marker_exists(&marker) {
            self.record_mirrored(digest);
            return Ok(true);
        }
        let url = format!(
            "{}{}",
            self.config.endpoint,
            uri_encode(&self.raw_path(digest), false)
        );
        let head_headers = self.sign_headers("HEAD", digest, EMPTY_SHA256, current_unix_secs());
        let head_status = self.run_curl("HEAD", &url, None, &head_headers)?;
        if !matches!(head_status, 200 | 204) {
            if !matches!(head_status, 403 | 404) {
                return Err(format!("S3 HEAD {digest} returned HTTP {head_status}"));
            }
            let put_headers = self.sign_headers("PUT", digest, digest.hex(), current_unix_secs());
            let put_status = self.run_curl("PUT", &url, Some(local_path), &put_headers)?;
            if !matches!(put_status, 200 | 201 | 204) {
                return Err(format!("S3 PUT {digest} returned HTTP {put_status}"));
            }
        }
        write_marker_atomic(&marker)?;
        self.record_mirrored(digest);
        Ok(true)
    }

    /// Uploads an immutable content-addressed object at exact `object_key` (bucket-relative)
    /// via `HEAD` + `PUT`, never overwriting an already-present object.
    /// Returns `Ok(true)` if newly uploaded, `Ok(false)` if already present.
    pub fn put_raw_object(
        &self,
        object_key: &str,
        local_path: &Path,
        payload_sha256_hex: &str,
    ) -> Result<bool, String> {
        let raw_path = format!("/{}/{}", self.config.bucket, object_key);
        let url = format!("{}{}", self.config.endpoint, uri_encode(&raw_path, false));
        let head_headers = self.signer().sign_headers(
            "HEAD",
            &raw_path,
            &[],
            &[],
            EMPTY_SHA256,
            current_unix_secs(),
        );
        let head_status = self.run_curl("HEAD", &url, None, &head_headers)?;
        if matches!(head_status, 200 | 204) {
            return Ok(false);
        }
        if !matches!(head_status, 403 | 404) {
            return Err(format!("S3 HEAD {object_key} returned HTTP {head_status}"));
        }
        let put_headers = self.signer().sign_headers(
            "PUT",
            &raw_path,
            &[],
            &[],
            payload_sha256_hex,
            current_unix_secs(),
        );
        let put_status = self.run_curl("PUT", &url, Some(local_path), &put_headers)?;
        if !matches!(put_status, 200 | 201 | 204) {
            return Err(format!("S3 PUT {object_key} returned HTTP {put_status}"));
        }
        Ok(true)
    }

    /// Best-effort delete of a raw-session segment object by its object key.
    pub fn delete_raw_object(&self, object_key: &str) -> Result<bool, String> {
        let raw_path = format!("/{}/{}", self.config.bucket, object_key);
        let url = format!("{}{}", self.config.endpoint, uri_encode(&raw_path, false));
        let headers = self.signer().sign_headers(
            "DELETE",
            &raw_path,
            &[],
            &[],
            EMPTY_SHA256,
            current_unix_secs(),
        );
        let status = self.run_curl("DELETE", &url, None, &headers)?;
        if !matches!(status, 200 | 204 | 404) {
            return Err(format!("S3 DELETE {object_key} returned HTTP {status}"));
        }
        Ok(true)
    }

    fn record_mirrored(&self, digest: &Digest) {
        crate::lock(&self.mirrored).insert(digest);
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

    fn run_curl(
        &self,
        method: &str,
        url: &str,
        upload_path: Option<&Path>,
        headers: &[(String, String)],
    ) -> Result<u16, String> {
        let cfg = self.build_curl_config(method, url, upload_path, headers)?;
        run_curl_with_config(&cfg)
    }

    fn build_curl_config(
        &self,
        method: &str,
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
        for (name, value) in std::iter::once(("Host", self.config.host.as_str()))
            .chain(headers.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        {
            let _ = writeln!(
                cfg,
                "header = \"{}\"",
                escape_curl_value(&format!("{name}: {value}"))?
            );
        }
        if let Some(path) = upload_path {
            if method != "PUT" {
                return Err(format!("curl upload method must be PUT, got {method}"));
            }
            let path_str = path
                .to_str()
                .ok_or_else(|| "artifact path is not valid UTF-8".to_string())?;
            cfg.push_str("request = \"PUT\"\n");
            let _ = writeln!(cfg, "upload-file = \"{}\"", escape_curl_value(path_str)?);
            cfg.push_str("header = \"Expect:\"\nconnect-timeout = 10\nmax-time = 600\n");
        } else {
            match method {
                "HEAD" => cfg.push_str("head\nconnect-timeout = 10\nmax-time = 20\n"),
                "DELETE" => {
                    cfg.push_str("request = \"DELETE\"\nconnect-timeout = 10\nmax-time = 20\n");
                }
                other => return Err(format!("unsupported curl method {other}")),
            }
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
        .map_err(|e| format!("spawn curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(e) = stdin.write_all(cfg.as_bytes())
    {
        let _ = child.wait();
        return Err(format!("write curl config: {e}"));
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait curl: {e}"))?;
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
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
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
        .map_err(|e| format!("create marker temp: {e}"))?;
    if let Err(e) = file.write_all(b"1\n").and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("write marker temp: {e}"));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp_path, marker_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("rename marker: {e}"));
    }
    Ok(())
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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
    let host = match port {
        Some(p) if p != default_port => format!("{host_lower}:{p}"),
        _ => host_lower,
    };
    Ok((format!("{scheme}://{host}"), host))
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
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(parse_port(p)?)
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
        .filter(|p| *p >= 1)
        .ok_or_else(|| format!("{ENV_S3_ENDPOINT} port must be 1..=65535"))
}

fn is_valid_bucket(bucket: &str) -> bool {
    let b = bucket.as_bytes();
    let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (3..=63).contains(&b.len())
        && ok(b[0])
        && ok(b[b.len() - 1])
        && b.iter().all(|&c| ok(c) || c == b'.' || c == b'-')
        && !bucket.contains("..")
}

fn is_valid_region(region: &str) -> bool {
    (1..=64).contains(&region.len())
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn normalize_prefix(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || t.contains(['?', '#', '\\'])
        || t.contains("..")
        || t.contains("//")
    {
        return Err(format!("{ENV_S3_PREFIX} contains invalid characters"));
    }
    let s = t.trim_matches('/');
    Ok(if s.is_empty() {
        String::new()
    } else {
        format!("{s}/")
    })
}

fn strip_matching_quotes(v: &str) -> &str {
    if v.len() >= 2
        && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')))
    {
        &v[1..v.len() - 1]
    } else {
        v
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

    #[test]
    fn mirrored_cache_and_loopback_contract() {
        const AK: &str = "AKIAIOSFODNN7EXAMPLE";
        const SK: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let mut cache = MirroredCache::with_capacity(2);
        let (d1, d2, d3) = (
            spawn_cas::sha256_of(b"1"),
            spawn_cas::sha256_of(b"2"),
            spawn_cas::sha256_of(b"3"),
        );
        cache.insert(&d1);
        cache.insert(&d2);
        cache.insert(&d3);
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains(&d1) && cache.contains(&d3));

        let creds = S3Credentials::from_parts(AK, SK).unwrap();
        let client = S3Offload::new_for_loopback_test(
            "http://127.0.0.1:9999",
            "test-bucket",
            1,
            creds.clone(),
            std::env::temp_dir(),
        )
        .unwrap();
        assert!(client.allow_http());
        assert!(
            S3Offload::new_for_loopback_test(
                "http://example.com",
                "test-bucket",
                1,
                creds,
                std::env::temp_dir()
            )
            .is_err()
        );
    }
}

#[cfg(test)]
#[path = "s3_offload_tests.rs"]
mod s3_offload_tests;
