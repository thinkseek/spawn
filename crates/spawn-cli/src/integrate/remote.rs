//! Remote gate execution on spawn-node v1: artifact publication, admin bridge/spool I/O,
//! queue follow/fallback, result judging, and failover policy sync.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spawn_cas::{Digest, GitOid, TREE_SKIP_REGISTRY};
use spawn_core::node_proto::artifact_path;
use spawn_core::node_proto::grant::{ArtifactRole, ArtifactUrl, NODE_OWNED_ENV};
use spawn_core::node_proto::result::{
    AUTH_FAILURE, AUTH_REVOKED, QUOTA_EXHAUSTED, RATE_LIMITED, ResultMeta, SCRATCH_BUDGET_EXCEEDED,
    Signal, TMPFS_BUDGET_EXCEEDED, Termination, WrapperErrorKind,
};
use spawn_host::git_border::{BorderRefTarget, GitBorderAdapter};
use spawn_host::workspace::DynRefLedger;
use spawn_host::{CasMerkleStore, RefLedger};
use spawn_postgres::{
    FaultNext, FaultOutcome, GateTmpfsSample, MAX_NODE_FAILOVER_MS, MIN_NODE_GRACE_MS,
    MIN_NODE_LEASE_TTL_MS, MIN_NODE_LOST_MS, NodeFailoverPolicy, PostgresStore, RemoteJob,
    RemoteJobKind, RemoteJobSpec, RemoteJobState, SweepOutcome,
};

use crate::gate::{self, GateFailure, Shortfall};
use crate::sources::{StrErr as _, lock_unpoison};

pub(super) const NODE_V1_LOST_SECS_ENV: &str = "SPAWN_NODE_V1_LOST_SECS";
pub(super) const NODE_LEASE_TTL_SECS_ENV: &str = "SPAWN_NODE_LEASE_TTL_SECS";
pub(super) const NODE_LEASE_GRACE_SECS_ENV: &str = "SPAWN_NODE_LEASE_GRACE_SECS";
pub(super) const QUEUE_WAIT_ENV: &str = "SPAWN_REMOTE_QUEUE_WAIT_SECS";
pub(super) const DEFAULT_QUEUE_WAIT: Duration = Duration::from_secs(30);
pub(super) const REQUIRED_QUEUE_WAIT: Duration = Duration::from_mins(30);
pub(super) const GATE_FLAGS: [&str; 4] = [
    "SPAWN_GATE_BASE_CHECK",
    "SPAWN_GATE_RED_UNSOLVED",
    "SPAWN_GATE_OWNER_CANDIDATE",
    "SPAWN_GATE_IMPACTED_CRATES",
];
pub(super) const NODE_SIZED_ENV: [&str; 3] = [
    "SPAWN_GATE_JOBS",
    "SPAWN_GATE_HOST_JOBS",
    "SPAWN_GATE_BUILD_JOBS",
];
pub(super) const LOCAL_ONLY_GATE_ENV: [&str; 1] = ["SPAWN_GATE_BIN"];
const NEW_NODE_ONLY_GATE_ENV: [&str; 1] = ["SPAWN_GATE_IMPACTED_CRATES"];
pub(super) const NEW_NODE_GATE_ENV_SWITCH: &str = "SPAWN_REMOTE_GATE_NEW_ENV";
pub(super) const OWNER_PRIORITY: i32 = 10;
pub(super) const ARTIFACTS_ENV: &str = "SPAWN_NODE_ARTIFACTS";
pub(super) const RESULTS_ENV: &str = "SPAWN_NODE_RESULTS";
pub(super) const ADMIN_URL_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_URL";
pub(super) const ADMIN_TOKEN_FILE_ENV: &str = "SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE";
pub(super) const GATE_TIMEOUT_S: u64 = 7200;
pub(super) const DEFAULT_GATE_MAX_ATTEMPTS: i32 = 3;
pub(super) const GATE_TMPFS_MB: i64 = 81_920;
#[cfg(test)]
pub(super) const ADAPTIVE_TMPFS_DEFAULT_MB: i64 = GATE_TMPFS_MB;
#[cfg(test)]
pub(super) const ADAPTIVE_TMPFS_CEILING_MB: i64 = 262_144;
const ADAPTIVE_TMPFS_SAMPLE_LIMIT: i64 = 10;
pub(super) const NODE_MIN_FREE_GB: &str = "8";
pub(super) const PG_MAJOR: &str = "16";
pub(super) const REGISTRY_MANIFEST: &str = "registry-manifest.json";
pub(super) const SPOOL_LOCK: &str = ".spool.lock";
pub(super) const RESULTS_PAGE: usize = 1000;
pub(super) const GATE_REMOTE_ENV: &str = "SPAWN_GATE_REMOTE";
pub(super) const BELIEVE_REJECT_ENV: &str = "SPAWN_GATE_REMOTE_BELIEVE_REJECT";
pub(super) const REMOTE_REQUIRED: &str =
    "no node's verdict, and this control plane judges no gate itself (remote_required)";
pub(super) const REMOTE_LOG_TAIL_BYTES: usize = 8 * 1024;

const ADMIN_CONNECT: Duration = Duration::from_secs(10);
const ADMIN_IO: Duration = Duration::from_mins(2);
const ADMIN_PUBLISH_MIN_BYTES_PER_SEC: u64 = 32 * 1024;
const ADMIN_KEEPALIVE_MAX_IDLE: Duration = Duration::from_secs(50);
const ADMIN_SLICE: Duration = Duration::from_millis(150);
const ADMIN_CONNECT_SLICE: Duration = Duration::from_millis(500);
const ADMIN_RECLAIM_IO: Duration = Duration::from_secs(5);
const ADMIN_LIST_IO: Duration = Duration::from_secs(30);
const ADMIN_CONTINUE: Duration = Duration::from_secs(3);
const ADMIN_MAX_ANSWER: u64 = 64 * 1024 * 1024;
const ADMIN_MIN_TOKEN: usize = 16;
const ADMIN_MAX_TOKEN_FILE: u64 = 4096;
const ADMIN_ARTIFACT_SIZE: &str = "Spawn-Artifact-Size";
const ADMIN_RETRY_FIRST: Duration = Duration::from_millis(500);
const ADMIN_RETRY_MOST: Duration = Duration::from_secs(30);
const ADMIN_RECLAIM_TRIES: u32 = 3;
pub(super) const ADMIN_PUBLISH_TRIES: u32 = 4;
const ADMIN_EXPECT_MIN_BYTES: u64 = 1_048_576;
const STOPPED: &str = "the judging was stopped";
const PRIMARY_EVERY: Duration = Duration::from_secs(1);
const PRIMARY_GRACE: Duration = Duration::from_mins(15);
const PRIMARY_READ_FAILURES: u32 = 5;
const PRIMARY_REGISTRY_EVERY: Duration = Duration::from_hours(1);

const ADMIN_CODES: [&str; 16] = [
    "unauthorized",
    "transfer_encoding",
    "content_length",
    "unexpected_body",
    "too_large",
    "bad_digest",
    "digest_mismatch",
    "short_body",
    "bad_manifest",
    "bad_result",
    "bad_result_file",
    "not_found",
    "method_not_allowed",
    "upload_in_flight",
    "io",
    "bad_request",
];

fn queue_wait_or(text: Option<&str>, default: Duration) -> Duration {
    Duration::from_secs(super::parse_pos_u64(text, default.as_secs()))
}

fn names_a_database(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.contains("postgres://") || lower.contains("postgresql://")
}

pub(super) fn grant_env(gate_env: &[(String, String)]) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = gate_env
        .iter()
        .filter(|(name, value)| {
            let k = name.as_str();
            (gate::GATE_ENV.contains(&k) || GATE_FLAGS.contains(&k))
                && !NODE_OWNED_ENV.contains(&k)
                && !NODE_SIZED_ENV.contains(&k)
                && !LOCAL_ONLY_GATE_ENV.contains(&k)
                && !names_a_database(value)
        })
        .cloned()
        .collect();
    env.insert(
        "SPAWN_GATE_MIN_FREE_GB".to_string(),
        NODE_MIN_FREE_GB.to_string(),
    );
    env.entry("LANG".to_string())
        .or_insert_with(|| "C.UTF-8".to_string());
    env
}

pub(super) fn grant_env_compat(
    gate_env: &[(String, String)],
    forward_new_node_env: bool,
) -> BTreeMap<String, String> {
    let mut env = grant_env(gate_env);
    if !forward_new_node_env {
        for name in NEW_NODE_ONLY_GATE_ENV {
            env.remove(name);
        }
    }
    env
}

pub(super) fn new_node_gate_env_enabled(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup(NEW_NODE_GATE_ENV_SWITCH).is_some_and(|v| v.trim() == "1")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Published {
    pub(super) digest: Digest,
    pub(super) size: u64,
}

impl Published {
    pub(super) fn url(&self, role: ArtifactRole) -> ArtifactUrl {
        ArtifactUrl {
            role,
            digest: self.digest.to_string(),
            size: self.size,
            url: artifact_path(&self.digest),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RegistryManifest {
    pub(super) registry: String,
    pub(super) pack: Published,
}

impl RegistryManifest {
    pub(super) fn to_json(&self) -> Value {
        json!({"registry": self.registry,
               "pack": {"digest": self.pack.digest.to_string(), "size": self.pack.size}})
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ControllerPack {
    pub(super) published: Published,
    pub(super) gate_requires: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Spool {
    Shared {
        artifacts: PathBuf,
        results: PathBuf,
    },
    Bridge(AdminBridge),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Unread {
    Unreadable(String),
    Unreached(String),
    Stopped,
}

fn sleep_until_or_stopped(pause: Duration, stopped: Stopped<'_>) -> bool {
    let until = Instant::now() + pause;
    while Instant::now() < until {
        if stopped() {
            return true;
        }
        std::thread::sleep(ADMIN_SLICE.min(until.saturating_duration_since(Instant::now())));
    }
    stopped()
}

fn shared_spool_live(results: &Path) -> Result<(), String> {
    let lock = results.join(SPOOL_LOCK);
    match std::fs::symlink_metadata(&lock) {
        Ok(m) if m.is_file() => Ok(()),
        Ok(_) => Err(format!("{} is no regular file", lock.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!(
            "{} holds no {SPOOL_LOCK}: the gateway's spool is not mounted there",
            results.display()
        )),
        Err(e) => Err(format!("{}: {e}", lock.display())),
    }
}

impl Spool {
    pub(super) fn read_stored(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Stored, Unread> {
        match self {
            Self::Shared { results, .. } => {
                read_stored(results, job_id, lease_epoch).map_err(Unread::Unreadable)
            }
            Self::Bridge(bridge) => bridge.read_stored(job_id, lease_epoch, deadline, stopped),
        }
    }

    pub(super) fn reclaim(&self, job_id: &str, lease_epoch: i64, stopped: Stopped<'_>) -> bool {
        let Self::Bridge(bridge) = self else {
            return true;
        };
        let mut pause = ADMIN_RETRY_FIRST;
        for attempt in 1..=ADMIN_RECLAIM_TRIES {
            if stopped() {
                eprintln!(
                    "integrate: stopped; {job_id}.{lease_epoch}'s result is left on the gateway"
                );
                return false;
            }
            match bridge.delete_result(
                job_id,
                lease_epoch,
                Instant::now() + ADMIN_RECLAIM_IO,
                stopped,
            ) {
                Ok(()) => return true,
                Err(BridgeFault::Transient(why)) if attempt < ADMIN_RECLAIM_TRIES => {
                    eprintln!("integrate: {why}; tried again");
                    let _ = sleep_until_or_stopped(pause, stopped);
                    pause *= 2;
                }
                Err(fault) => {
                    eprintln!("integrate: {fault}; the result is left on the gateway");
                    return false;
                }
            }
        }
        false
    }

    pub(super) fn live(&self) -> Result<(), String> {
        match self {
            Self::Shared { results, .. } => shared_spool_live(results),
            Self::Bridge(_) => Ok(()),
        }
    }

    pub(super) fn agent_result(
        &self,
        job_id: &str,
        lease_epoch: i64,
        staging: &Path,
    ) -> Result<PathBuf, Unread> {
        match self {
            Self::Shared { results, .. } => {
                shared_spool_live(results).map_err(Unread::Unreached)?;
                let dir = results.join(format!("{job_id}.{lease_epoch}"));
                match std::fs::symlink_metadata(dir.join("meta.json")) {
                    Ok(m) if m.is_file() => Ok(dir),
                    Ok(_) => Err(Unread::Unreadable(format!(
                        "{}/meta.json is no file",
                        dir.display()
                    ))),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        Err(Unread::Unreadable(format!(
                            "{} holds no stored result of a completed job",
                            dir.display()
                        )))
                    }
                    Err(e) => Err(Unread::Unreached(format!("{}: {e}", dir.display()))),
                }
            }
            Self::Bridge(bridge) => {
                bridge.agent_result(job_id, lease_epoch, staging)?;
                Ok(staging.to_path_buf())
            }
        }
    }

    pub(super) fn remove_agent_result(&self, job_id: &str, lease_epoch: i64) -> bool {
        match self {
            Self::Shared { results, .. } => {
                let dir = results.join(format!("{job_id}.{lease_epoch}"));
                match std::fs::remove_dir_all(&dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        eprintln!("integrate: remove {}: {e}", dir.display());
                        false
                    }
                    _ => true,
                }
            }
            Self::Bridge(_) => self.reclaim(job_id, lease_epoch, &|| false),
        }
    }

    pub(super) fn agent_results_page(&self, after: Option<&str>) -> Result<ResultsPage, String> {
        match self {
            Self::Shared { results, .. } => {
                let mut names: Vec<String> = match std::fs::read_dir(results) {
                    Ok(entries) => entries
                        .filter_map(Result::ok)
                        .filter_map(|e| e.file_name().into_string().ok())
                        .filter(|n| is_result_name(n) && after.is_none_or(|a| n.as_str() > a))
                        .collect(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(e) => return Err(format!("{}: {e}", results.display())),
                };
                names.sort_unstable();
                let next_after = if names.len() > RESULTS_PAGE {
                    names.truncate(RESULTS_PAGE);
                    names.last().cloned()
                } else {
                    None
                };
                Ok(ResultsPage { names, next_after })
            }
            Self::Bridge(bridge) => bridge
                .list_results_page(after, Instant::now() + ADMIN_LIST_IO, &|| false)
                .map_err(|f| f.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultsPage {
    pub(crate) names: Vec<String>,
    pub(crate) next_after: Option<String>,
}

impl ResultsPage {
    pub(crate) fn agent_results(&self) -> Vec<(String, i64)> {
        self.names
            .iter()
            .filter_map(|name| {
                let (job, epoch) = name.rsplit_once('.')?;
                let epoch = epoch.parse::<i64>().ok()?;
                job.starts_with("agent-").then(|| (job.to_string(), epoch))
            })
            .collect()
    }
}

pub(crate) fn is_result_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(job, epoch)| {
        spawn_core::node_proto::is_job_id(job)
            && spawn_core::node_proto::codec::parse_decimal(epoch).is_ok()
    })
}

pub(super) fn page_problem(
    after: Option<&str>,
    names: &[String],
    next: Option<&str>,
) -> Option<String> {
    if let Some(name) = names.iter().find(|n| !is_result_name(n)) {
        return Some(format!("{name:?} is no result's name"));
    }
    if !names.windows(2).all(|p| p[0] < p[1]) {
        return Some("its names are not strictly ascending".to_string());
    }
    if let (Some(after), Some(first)) = (after, names.first())
        && first.as_str() <= after
    {
        return Some(format!("its first name {first:?} is not past {after:?}"));
    }
    match next {
        Some(n) if names.last().map(String::as_str) != Some(n) => Some(format!(
            "the next page cannot start after {n:?}, not its last name"
        )),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BridgeFault {
    Transient(String),
    Permanent(String),
    Absent(String),
}

impl std::fmt::Display for BridgeFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(w) | Self::Permanent(w) | Self::Absent(w) => f.write_str(w),
        }
    }
}

pub(super) type Stopped<'a> = &'a dyn Fn() -> bool;

struct Deadlined<'a> {
    stream: &'a TcpStream,
    until: std::cell::Cell<Instant>,
    stopped: Stopped<'a>,
}

fn io_err(kind: std::io::ErrorKind, why: &str) -> std::io::Error {
    std::io::Error::new(kind, why.to_string())
}

fn bad_data(why: &str) -> std::io::Error {
    io_err(std::io::ErrorKind::InvalidData, why)
}

impl<'a> Deadlined<'a> {
    fn new(stream: &'a TcpStream, until: Instant, stopped: Stopped<'a>) -> Self {
        Self {
            stream,
            until: std::cell::Cell::new(until),
            stopped,
        }
    }

    fn wait<T>(&self, mut op: impl FnMut(Duration) -> std::io::Result<T>) -> std::io::Result<T> {
        let stalled = Instant::now() + ADMIN_IO;
        loop {
            if (self.stopped)() {
                return Err(std::io::Error::other(STOPPED));
            }
            let left = self
                .until
                .get()
                .min(stalled)
                .saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io_err(std::io::ErrorKind::TimedOut, "the deadline passed"));
            }
            match op(left.min(ADMIN_SLICE)) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                other => return other,
            }
        }
    }
}

impl std::io::Read for Deadlined<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut s = self.stream;
        self.wait(|slice| {
            s.set_read_timeout(Some(slice))?;
            std::io::Read::read(&mut s, buf)
        })
    }
}

impl std::io::Write for Deadlined<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut s = self.stream;
        self.wait(|slice| {
            s.set_write_timeout(Some(slice))?;
            std::io::Write::write(&mut s, buf)
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut s = self.stream;
        std::io::Write::flush(&mut s)
    }
}

type AdminReader<'a> = std::io::BufReader<Deadlined<'a>>;

pub(super) struct AdminBridge {
    addr: SocketAddr,
    token: String,
    pool: Arc<Mutex<Option<(TcpStream, Instant)>>>,
}

impl Clone for AdminBridge {
    fn clone(&self) -> Self {
        Self {
            addr: self.addr,
            token: self.token.clone(),
            pool: Arc::clone(&self.pool),
        }
    }
}

impl PartialEq for AdminBridge {
    fn eq(&self, other: &Self) -> bool {
        self.addr == other.addr && self.token == other.token
    }
}

impl Eq for AdminBridge {}

#[allow(clippy::missing_fields_in_debug)]
impl std::fmt::Debug for AdminBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminBridge")
            .field("addr", &self.addr)
            .field("token", &"<hidden>")
            .finish()
    }
}

#[derive(Clone, Copy)]
enum Upload<'a> {
    Empty,
    Bytes(&'a [u8]),
    File(&'a Path),
}

enum Interim {
    Continue,
    Silent,
    Final(AdminAnswer),
}

struct AdminAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl AdminAnswer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn error_code(&self) -> Option<String> {
        serde_json::from_slice::<Value>(&self.body)
            .ok()?
            .get("error")?
            .as_str()
            .map(str::to_owned)
    }

    fn said(&self) -> String {
        match self
            .error_code()
            .filter(|c| ADMIN_CODES.contains(&c.as_str()))
        {
            Some(code) => format!("{} {code}", self.status),
            None => self.status.to_string(),
        }
    }

    fn fault(&self, what: &str) -> BridgeFault {
        let why = format!("{what}: {}", self.said());
        match self.status {
            404 => BridgeFault::Absent(why),
            409 | 429 | 502 | 503 | 504 => BridgeFault::Transient(why),
            _ => BridgeFault::Permanent(why),
        }
    }

    fn is_short_body(&self) -> bool {
        self.status == 400 && self.error_code().as_deref() == Some("short_body")
    }
}

enum ReadFault {
    Bridge(BridgeFault),
    Corrupt(String),
}

impl From<BridgeFault> for ReadFault {
    fn from(fault: BridgeFault) -> Self {
        Self::Bridge(fault)
    }
}

fn io_fault(what: &str, error: &std::io::Error) -> BridgeFault {
    let why = format!("{what}: {error}");
    if error.kind() == std::io::ErrorKind::InvalidData {
        BridgeFault::Permanent(why)
    } else {
        BridgeFault::Transient(why)
    }
}

struct Discard<'a>(&'a Path, bool);

impl<'a> Discard<'a> {
    fn file(path: &'a Path) -> Self {
        Self(path, false)
    }
    fn dir(path: &'a Path) -> Self {
        Self(path, true)
    }
    fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Discard<'_> {
    fn drop(&mut self) {
        if self.1 {
            remove_tree(self.0);
        } else {
            let _ = std::fs::remove_file(self.0);
        }
    }
}

fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

fn check_deadline(deadline: Instant, what: &str) -> Result<(), BridgeFault> {
    if deadline.saturating_duration_since(Instant::now()).is_zero() {
        return Err(BridgeFault::Transient(format!(
            "{what}: its deadline passed"
        )));
    }
    Ok(())
}

impl AdminBridge {
    pub(super) fn new(url: &str, token_file: &Path) -> Result<Self, String> {
        Ok(Self {
            addr: Self::address(url)?,
            token: Self::read_token(token_file)?,
            pool: Arc::new(Mutex::new(None)),
        })
    }

    fn write_head(
        &self,
        writer: &mut Deadlined<'_>,
        method: &str,
        target: &str,
        conn: &str,
        extra: &str,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let head = format!(
            "{method} {target} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
             Connection: {conn}\r\n{extra}\r\n",
            self.addr, self.token
        );
        writer.write_all(head.as_bytes())?;
        writer.flush()
    }

    fn address(url: &str) -> Result<SocketAddr, String> {
        let shape = || {
            format!(
                "{ADMIN_URL_ENV} must be http://<loopback ip>:<port> (127.0.0.1 or [::1]; \
                 the bridge is reached on loopback, through a tunnel when the gateway is on \
                 another host)"
            )
        };
        let rest = url.trim().strip_prefix("http://").ok_or_else(shape)?;
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let addr: SocketAddr = rest.parse().map_err(|_| shape())?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(shape());
        }
        Ok(addr)
    }

    fn read_token(path: &Path) -> Result<String, String> {
        use std::os::unix::fs::OpenOptionsExt as _;
        let shown = path.display();
        let bad = |msg: &str| format!("{ADMIN_TOKEN_FILE_ENV} {shown} {msg}");
        let fail = |e: std::io::Error| format!("{ADMIN_TOKEN_FILE_ENV} {shown}: {e}");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
                    .bits()
                    .cast_signed(),
            )
            .open(path)
            .map_err(fail)?;
        let meta = file.metadata().map_err(fail)?;
        if !meta.file_type().is_file() {
            return Err(bad("must be a regular file"));
        }
        let mode = meta.mode() & 0o7777;
        if mode != 0o400 && mode != 0o600 {
            return Err(bad(&format!("has mode {mode:o}: must be 0400 or 0600")));
        }
        let mut bytes = Vec::new();
        file.take(ADMIN_MAX_TOKEN_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(fail)?;
        if bytes.len() as u64 > ADMIN_MAX_TOKEN_FILE {
            return Err(bad(&format!("is over {ADMIN_MAX_TOKEN_FILE} bytes")));
        }
        let text = String::from_utf8(bytes).map_err(|_| bad("is not UTF-8"))?;
        let token = text.trim();
        if token.len() < ADMIN_MIN_TOKEN || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(bad(&format!(
                "must hold one token of at least {ADMIN_MIN_TOKEN} visible ASCII bytes"
            )));
        }
        Ok(token.to_string())
    }

    fn call(
        &self,
        method: &str,
        target: &str,
        upload: Upload<'_>,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<AdminAnswer, BridgeFault> {
        let what = format!("the admin bridge {method} {target}");
        check_deadline(deadline, &what)?;
        let mut retried = false;
        loop {
            let now = Instant::now();
            let pooled = lock_unpoison(&self.pool)
                .take()
                .filter(|(_, used)| now.saturating_duration_since(*used) < ADMIN_KEEPALIVE_MAX_IDLE)
                .map(|(s, _)| s);
            let (stream, reused) = match pooled {
                Some(s) => (s, true),
                None => (
                    self.connect(deadline, stopped)
                        .map_err(|e| io_fault(&what, &e))?,
                    false,
                ),
            };
            match self.exchange(&stream, method, target, upload, deadline, stopped) {
                Ok(answer) => {
                    let reusable = answer.status < 500
                        && !answer.headers.iter().any(|(k, v)| {
                            k.eq_ignore_ascii_case("Connection")
                                && v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"))
                        });
                    if reusable {
                        *lock_unpoison(&self.pool) = Some((stream, Instant::now()));
                    }
                    return Ok(answer);
                }
                Err(error)
                    if reused
                        && !retried
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::ConnectionAborted
                        ) =>
                {
                    retried = true;
                    eprintln!(
                        "integrate: {what}: the pooled keep-alive socket was stale \
                         ({error}); opening one fresh connection and retrying once"
                    );
                }
                Err(error) => return Err(io_fault(&what, &error)),
            }
        }
    }

    fn exchange(
        &self,
        stream: &TcpStream,
        method: &str,
        target: &str,
        upload: Upload<'_>,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> std::io::Result<AdminAnswer> {
        let (len, mut body): (Option<u64>, Box<dyn std::io::Read + '_>) = match upload {
            Upload::Empty => (None, Box::new(std::io::empty())),
            Upload::Bytes(b) => (Some(b.len() as u64), Box::new(b)),
            Upload::File(path) => {
                let file = std::fs::File::open(path)
                    .map_err(|e| bad_data(&format!("{}: {e}", path.display())))?;
                let len = file
                    .metadata()
                    .map_err(|e| bad_data(&format!("{}: {e}", path.display())))?
                    .len();
                (Some(len), Box::new(file.take(len)))
            }
        };
        let mut writer = Deadlined::new(stream, deadline, stopped);
        let mut reader = std::io::BufReader::new(Deadlined::new(stream, deadline, stopped));
        let expect_continue = len.is_some_and(|l| l >= ADMIN_EXPECT_MIN_BYTES);
        let extra = match len {
            None => String::new(),
            Some(l) if expect_continue => {
                format!("Content-Length: {l}\r\nExpect: 100-continue\r\n")
            }
            Some(l) => format!("Content-Length: {l}\r\n"),
        };
        self.write_head(&mut writer, method, target, "keep-alive", &extra)?;
        let Some(len) = len else {
            let (status, headers) = Self::read_final_head(&mut reader)?;
            return Self::finish(&mut reader, status, headers, method == "HEAD");
        };
        if expect_continue && let Interim::Final(answer) = Self::interim(&mut reader, deadline)? {
            return Ok(answer);
        }
        let sent = Self::send(&mut writer, &mut body, len);
        if sent.is_err() {
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
        let ans = Self::read_final_head(&mut reader)
            .and_then(|(status, headers)| Self::finish(&mut reader, status, headers, false));
        match (ans, sent) {
            (Ok(answer), _) => Ok(answer),
            (Err(_), Err(e)) | (Err(e), Ok(())) => Err(e),
        }
    }

    fn connect(&self, deadline: Instant, stopped: Stopped<'_>) -> std::io::Result<TcpStream> {
        let until = deadline.min(Instant::now() + ADMIN_CONNECT);
        loop {
            if stopped() {
                return Err(std::io::Error::other(STOPPED));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io_err(
                    std::io::ErrorKind::TimedOut,
                    "connecting took too long",
                ));
            }
            match TcpStream::connect_timeout(&self.addr, left.min(ADMIN_CONNECT_SLICE)) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) => {}
                other => return other,
            }
        }
    }

    fn interim(reader: &mut AdminReader<'_>, deadline: Instant) -> std::io::Result<Interim> {
        use std::io::BufRead as _;
        reader
            .get_ref()
            .until
            .set(deadline.min(Instant::now() + ADMIN_CONTINUE));
        let waited = match reader.fill_buf() {
            Ok([]) => Err(io_err(
                std::io::ErrorKind::UnexpectedEof,
                "the bridge closed before answering",
            )),
            Ok(_) => Self::head(reader).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => Ok(None),
            Err(e) => Err(e),
        };
        reader.get_ref().until.set(deadline);
        match waited? {
            None => Ok(Interim::Silent),
            Some((100, headers)) => {
                Self::interim_framing(&headers)?;
                Ok(Interim::Continue)
            }
            Some((status, headers)) => {
                Self::finish(reader, status, headers, false).map(Interim::Final)
            }
        }
    }

    fn interim_framing(headers: &[(String, String)]) -> std::io::Result<()> {
        if !header_values(headers, "Transfer-Encoding").is_empty() {
            return Err(bad_data("a 100 Continue with a Transfer-Encoding"));
        }
        match header_values(headers, "Content-Length").as_slice() {
            [] | ["0"] => Ok(()),
            _ => Err(bad_data("a 100 Continue with a body's length")),
        }
    }

    fn send(
        writer: &mut Deadlined<'_>,
        body: &mut dyn std::io::Read,
        len: u64,
    ) -> std::io::Result<()> {
        use std::io::Write as _;
        let mut out = std::io::BufWriter::with_capacity(256 * 1024, writer);
        if std::io::copy(body, &mut out)? != len {
            return Err(io_err(
                std::io::ErrorKind::UnexpectedEof,
                "the upload changed while it was sent",
            ));
        }
        out.flush()
    }

    fn head(reader: &mut AdminReader<'_>) -> std::io::Result<(u16, Vec<(String, String)>)> {
        use std::io::BufRead as _;
        let mut limited = std::io::Read::take(&mut *reader, 16 * 1024);
        let mut line = String::new();
        if limited.read_line(&mut line)? == 0 {
            return Err(io_err(
                std::io::ErrorKind::UnexpectedEof,
                "the bridge closed before answering",
            ));
        }
        let status = line
            .strip_suffix("\r\n")
            .and_then(|s| s.strip_prefix("HTTP/1.1 "))
            .and_then(|rest| {
                let (code, after) = (rest.get(..3)?, rest.get(3..)?);
                let ok = code.bytes().all(|b| b.is_ascii_digit())
                    && (after.is_empty() || after.starts_with(' '))
                    && !after.bytes().any(|b| b == 0x7f || (b < 0x20 && b != b'\t'));
                ok.then(|| code.parse().ok()).flatten()
            })
            .ok_or_else(|| bad_data("not an HTTP status line"))?;
        let mut headers = Vec::new();
        loop {
            line.clear();
            limited.read_line(&mut line)?;
            let text = line
                .strip_suffix("\r\n")
                .ok_or_else(|| bad_data("the answer's head ended early"))?;
            if text.is_empty() {
                return Ok((status, headers));
            }
            if text.contains('\r') {
                return Err(bad_data("a header line"));
            }
            let (name, value) = text
                .split_once(':')
                .ok_or_else(|| bad_data("a header line"))?;
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            {
                return Err(bad_data("a header's name"));
            }
            if value.bytes().any(|b| b == 0x7f || (b < 0x20 && b != b'\t')) {
                return Err(bad_data("a header's value"));
            }
            headers.push((
                name.to_string(),
                value.trim_matches([' ', '\t']).to_string(),
            ));
        }
    }

    fn read_final_head(
        reader: &mut AdminReader<'_>,
    ) -> std::io::Result<(u16, Vec<(String, String)>)> {
        loop {
            let (status, headers) = Self::head(reader)?;
            if status != 100 {
                return Ok((status, headers));
            }
            Self::interim_framing(&headers)?;
        }
    }

    fn body_length(headers: &[(String, String)]) -> std::io::Result<Option<u64>> {
        if !header_values(headers, "Transfer-Encoding").is_empty() {
            return Err(bad_data("an answer with a Transfer-Encoding"));
        }
        let lengths = header_values(headers, "Content-Length");
        if lengths.len() > 1 {
            return Err(bad_data("an answer with a repeated Content-Length"));
        }
        lengths
            .first()
            .map(|v| {
                (!v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| v.parse::<u64>().ok())
                    .flatten()
                    .ok_or_else(|| bad_data("an answer with a malformed Content-Length"))
            })
            .transpose()
    }

    fn finish(
        reader: &mut AdminReader<'_>,
        status: u16,
        headers: Vec<(String, String)>,
        head_only: bool,
    ) -> std::io::Result<AdminAnswer> {
        let length = Self::body_length(&headers)?;
        let mut body = Vec::new();
        if !head_only {
            let len = length.ok_or_else(|| bad_data("an answer without one Content-Length"))?;
            if len > ADMIN_MAX_ANSWER {
                return Err(bad_data("an answer over 64 MiB"));
            }
            std::io::Read::take(&mut *reader, len).read_to_end(&mut body)?;
            if body.len() as u64 != len {
                return Err(io_err(
                    std::io::ErrorKind::UnexpectedEof,
                    "the answer's body ended early",
                ));
            }
        }
        Ok(AdminAnswer {
            status,
            headers,
            body,
        })
    }

    fn head_artifact_while(
        &self,
        digest: &Digest,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Option<u64>, BridgeFault> {
        let target = format!("/internal/v1/artifacts/{digest}");
        let what = format!("the admin bridge HEAD {target}");
        let answer = self.call("HEAD", &target, Upload::Empty, deadline, stopped)?;
        match answer.status {
            200 => answer
                .header(ADMIN_ARTIFACT_SIZE)
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse().ok())
                .map(Some)
                .ok_or_else(|| BridgeFault::Permanent(format!("{what}: no size"))),
            404 => Ok(None),
            _ => Err(answer.fault(&what)),
        }
    }

    pub(super) fn publish_budget(size: u64) -> Duration {
        ADMIN_IO + Duration::from_secs(size / ADMIN_PUBLISH_MIN_BYTES_PER_SEC)
    }

    pub(super) fn publish(
        &self,
        file: &Path,
        published: &Published,
        stopped: Stopped<'_>,
    ) -> Result<(), String> {
        let target = format!("/internal/v1/artifacts/{}", published.digest);
        let what = format!("the admin bridge PUT {target}");
        let mut pause = ADMIN_RETRY_FIRST;
        for attempt in 1..=ADMIN_PUBLISH_TRIES {
            if stopped() {
                return Err(STOPPED.to_string());
            }
            let deadline = Instant::now() + Self::publish_budget(published.size);
            if self
                .head_artifact_while(&published.digest, deadline, stopped)
                .se()?
                == Some(published.size)
            {
                return Ok(());
            }
            let answer = self
                .call("PUT", &target, Upload::File(file), deadline, stopped)
                .se()?;
            if answer.status == 200 {
                return Ok(());
            }
            let fault = answer.fault(&what);
            if !answer.is_short_body() || attempt == ADMIN_PUBLISH_TRIES {
                return Err(fault.to_string());
            }
            eprintln!(
                "integrate: {fault}; publish try {attempt} of {ADMIN_PUBLISH_TRIES} ended \
                 short_body; retry in {} ms",
                pause.as_millis()
            );
            if sleep_until_or_stopped(pause, stopped) {
                return Err(STOPPED.to_string());
            }
            pause = (pause * 2).min(ADMIN_RETRY_MOST);
        }
        unreachable!("the publish loop returns on every attempt")
    }

    pub(super) fn put_manifest(&self, bytes: &[u8], stopped: Stopped<'_>) -> Result<(), String> {
        let target = "/internal/v1/registry-manifest";
        let answer = self
            .call(
                "PUT",
                target,
                Upload::Bytes(bytes),
                Instant::now() + ADMIN_IO,
                stopped,
            )
            .se()?;
        if answer.status == 200 {
            Ok(())
        } else {
            Err(answer
                .fault(&format!("the admin bridge PUT {target}"))
                .to_string())
        }
    }

    fn result_file(
        &self,
        job_id: &str,
        lease_epoch: i64,
        file: &str,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Vec<u8>, BridgeFault> {
        let target = format!("/internal/v1/results/{job_id}.{lease_epoch}/{file}");
        let answer = self.call("GET", &target, Upload::Empty, deadline, stopped)?;
        if answer.status == 200 {
            Ok(answer.body)
        } else {
            Err(answer.fault(&format!("the admin bridge GET {target}")))
        }
    }

    pub(super) fn read_stored(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Stored, Unread> {
        let mut pause = ADMIN_RETRY_FIRST;
        loop {
            if stopped() {
                return Err(Unread::Stopped);
            }
            let attempt = (|| -> Result<Stored, ReadFault> {
                let line = self.result_file(job_id, lease_epoch, "meta.json", deadline, stopped)?;
                let meta = stored_meta(&line, job_id, lease_epoch).map_err(ReadFault::Corrupt)?;
                let log = self.result_file(job_id, lease_epoch, "log", deadline, stopped)?;
                bound_log(meta, log).map_err(ReadFault::Corrupt)
            })();
            let why = match attempt {
                _ if stopped() => return Err(Unread::Stopped),
                Ok(stored) => return Ok(stored),
                Err(ReadFault::Corrupt(w) | ReadFault::Bridge(BridgeFault::Absent(w))) => {
                    return Err(Unread::Unreadable(w));
                }
                Err(ReadFault::Bridge(BridgeFault::Permanent(w))) => {
                    return Err(Unread::Unreached(w));
                }
                Err(ReadFault::Bridge(BridgeFault::Transient(w))) => w,
            };
            if Instant::now() + pause >= deadline {
                return Err(Unread::Unreached(why));
            }
            eprintln!("integrate: {why}; read again in {} ms", pause.as_millis());
            if sleep_until_or_stopped(pause, stopped) {
                return Err(Unread::Stopped);
            }
            pause = (pause * 2).min(ADMIN_RETRY_MOST);
        }
    }

    fn download(
        &self,
        target: &str,
        into: &mut std::fs::File,
        limit: u64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<Option<u64>, BridgeFault> {
        let what = format!("the admin bridge GET {target}");
        check_deadline(deadline, &what)?;
        let fault = |e: std::io::Error| io_fault(&what, &e);
        let stream = self.connect(deadline, stopped).map_err(fault)?;
        let mut writer = Deadlined::new(&stream, deadline, stopped);
        let mut reader = std::io::BufReader::new(Deadlined::new(&stream, deadline, stopped));
        self.write_head(&mut writer, "GET", target, "close", "")
            .map_err(fault)?;
        let (status, headers) = Self::read_final_head(&mut reader).map_err(fault)?;
        if status != 200 {
            return Err(Self::finish(&mut reader, status, headers, false)
                .map_err(fault)?
                .fault(&what));
        }
        let length = Self::body_length(&headers)
            .map_err(fault)?
            .ok_or_else(|| BridgeFault::Permanent(format!("{what}: no Content-Length")))?;
        if length > limit {
            return Ok(None);
        }
        let copied =
            std::io::copy(&mut std::io::Read::take(&mut reader, length), into).map_err(fault)?;
        if copied != length {
            return Err(io_fault(
                &what,
                &io_err(
                    std::io::ErrorKind::UnexpectedEof,
                    "the answer's body ended early",
                ),
            ));
        }
        Ok(Some(length))
    }

    pub(super) fn agent_result(
        &self,
        job_id: &str,
        lease_epoch: i64,
        staging: &Path,
    ) -> Result<(), Unread> {
        let deadline = Instant::now() + ADMIN_IO;
        let stopped: Stopped<'_> = &|| false;
        let unreached = |fault: BridgeFault| match fault {
            BridgeFault::Absent(w) => Unread::Unreadable(w),
            BridgeFault::Transient(w) | BridgeFault::Permanent(w) => Unread::Unreached(w),
        };
        let line = self
            .result_file(job_id, lease_epoch, "meta.json", deadline, stopped)
            .map_err(unreached)?;
        let log = self
            .result_file(job_id, lease_epoch, "log", deadline, stopped)
            .map_err(unreached)?;
        let local = |e: std::io::Error| Unread::Unreached(format!("{}: {e}", staging.display()));
        std::fs::create_dir_all(staging).map_err(local)?;
        std::fs::write(staging.join("meta.json"), &line).map_err(local)?;
        std::fs::write(staging.join("log"), &log).map_err(local)?;
        let named = ResultMeta::parse(line.strip_suffix(b"\n").unwrap_or(&line))
            .map_or(0, |m| m.bundle_bytes());
        if named == 0 {
            return Ok(());
        }
        let path = staging.join("bundle");
        let mut file = std::fs::File::create_new(&path).map_err(local)?;
        let target = format!("/internal/v1/results/{job_id}.{lease_epoch}/bundle");
        let limit = spawn_core::node_proto::Limit::ResultBundle.bytes() as u64;
        match self.download(&target, &mut file, limit, deadline, stopped) {
            Ok(Some(_)) => Ok(()),
            Ok(None) | Err(BridgeFault::Absent(_)) => {
                drop(file);
                std::fs::remove_file(&path).map_err(local)
            }
            Err(fault) => Err(unreached(fault)),
        }
    }

    pub(super) fn list_results_page(
        &self,
        after: Option<&str>,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<ResultsPage, BridgeFault> {
        #[derive(serde::Deserialize)]
        struct Listed {
            results: Vec<String>,
            #[serde(default)]
            next_after: Option<String>,
        }
        let target = after.map_or_else(
            || "/internal/v1/results".to_string(),
            |name| format!("/internal/v1/results?after={name}"),
        );
        let what = format!("the admin bridge GET {target}");
        let answer = self.call("GET", &target, Upload::Empty, deadline, stopped)?;
        if answer.status != 200 {
            return Err(answer.fault(&what));
        }
        let listed = serde_json::from_slice::<Listed>(&answer.body)
            .map_err(|e| BridgeFault::Permanent(format!("{what}: {e}")))?;
        if let Some(problem) = page_problem(after, &listed.results, listed.next_after.as_deref()) {
            return Err(BridgeFault::Permanent(format!("{what}: {problem}")));
        }
        Ok(ResultsPage {
            names: listed.results,
            next_after: listed.next_after,
        })
    }

    pub(super) fn delete_result(
        &self,
        job_id: &str,
        lease_epoch: i64,
        deadline: Instant,
        stopped: Stopped<'_>,
    ) -> Result<(), BridgeFault> {
        let target = format!("/internal/v1/results/{job_id}.{lease_epoch}");
        let answer = self.call("DELETE", &target, Upload::Empty, deadline, stopped)?;
        match answer.status {
            200 | 404 => Ok(()),
            _ => Err(answer.fault(&format!("the admin bridge DELETE {target}"))),
        }
    }
}

fn unique(tag: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        ".{tag}-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        super::now_ms()
    )
}

fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    hash_reader(&mut std::fs::File::open(path)?)
}

fn hash_reader(reader: &mut impl std::io::Read) -> std::io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((hex(&hasher.finalize()), size))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn ran(command: &mut Command, what: &str) -> Result<Vec<u8>, String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {what}: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "{what} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn touch_mtime(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

#[derive(Clone, Debug)]
pub(super) struct Artifacts {
    root: PathBuf,
    bridge: Option<AdminBridge>,
}

enum D6BundleAttemptError {
    BundleCreate(String),
    Fatal(String),
}

impl D6BundleAttemptError {
    fn into_message(self) -> String {
        match self {
            Self::BundleCreate(m) | Self::Fatal(m) => m,
        }
    }
}

struct D6Export<'a> {
    cas: &'a CasMerkleStore,
    ledger: &'a dyn RefLedger,
    mirror: Option<&'a Path>,
}

fn validate_scenarios_at(scenarios_at: &Path) -> Result<(), String> {
    if scenarios_at.is_absolute()
        || scenarios_at
            .components()
            .any(|p| !matches!(p, std::path::Component::Normal(_)))
        || scenarios_at.as_os_str().is_empty()
    {
        return Err(format!(
            "the scenarios' place {} is not a relative path",
            scenarios_at.display()
        ));
    }
    Ok(())
}

fn write_staged_file(destination: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::fs::write(destination, bytes).map_err(|e| format!("{}: {e}", destination.display()))?;
    std::fs::set_permissions(destination, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", destination.display()))
}

impl Artifacts {
    const REGISTRY_PACK_CACHE_KIND: &str = "registry-v3";

    pub(super) fn new(root: PathBuf) -> Self {
        Self { root, bridge: None }
    }

    pub(super) fn bridged(staging: PathBuf, bridge: AdminBridge) -> Self {
        Self {
            root: staging,
            bridge: Some(bridge),
        }
    }

    pub(super) fn path_of(&self, digest: &Digest) -> PathBuf {
        self.root
            .join(digest.algo().name())
            .join(digest.shard())
            .join(digest.hex())
    }

    fn scratch(&self, tag: &str) -> Result<PathBuf, String> {
        let dir = self.root.join(".tmp");
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(dir.join(unique(tag)))
    }

    pub(super) fn put_file(&self, file: &Path, stopped: Stopped<'_>) -> Result<Published, String> {
        let _staged = self.bridge.as_ref().map(|_| Discard::file(file));
        let (hex, size) = hash_file(file).ctx(file.display())?;
        let digest =
            Digest::parse(&format!("sha256:{hex}")).map_err(|e| format!("digest: {e:?}"))?;
        if let Some(bridge) = &self.bridge {
            let published = Published { digest, size };
            bridge.publish(file, &published, stopped)?;
            return Ok(published);
        }
        let target = self.path_of(&digest);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ctx(parent.display())?;
        }
        let _ = touch_mtime(file);
        std::fs::rename(file, &target).ctx(target.display())?;
        Ok(Published { digest, size })
    }

    pub(super) fn put_open_copy(
        &self,
        file: &mut std::fs::File,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let scratch = self.scratch("copy")?;
        let guard = Discard::file(&scratch);
        let mut out = std::fs::File::create(&scratch).ctx(scratch.display())?;
        std::io::copy(file, &mut out).ctx(scratch.display())?;
        guard.keep();
        self.put_file(&scratch, stopped)
    }

    pub(super) fn put_bytes(
        &self,
        bytes: &[u8],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let scratch = self.scratch("bytes")?;
        let guard = Discard::file(&scratch);
        std::fs::write(&scratch, bytes).ctx(scratch.display())?;
        guard.keep();
        self.put_file(&scratch, stopped)
    }

    fn cache_path(&self, kind: &str, key: &str) -> PathBuf {
        self.root.join(".cache").join(format!("{kind}-{key}"))
    }

    fn cached(
        &self,
        kind: &str,
        key: &str,
        stopped: Stopped<'_>,
    ) -> Result<Option<Published>, String> {
        if stopped() {
            return Err(STOPPED.to_string());
        }
        let cache_path = self.cache_path(kind, key);
        let Some((digest, size)) = std::fs::read_to_string(&cache_path).ok().and_then(|text| {
            let mut w = text.split_whitespace();
            Some((
                Digest::parse(w.next()?).ok()?,
                w.next()?.parse::<u64>().ok()?,
            ))
        }) else {
            return Ok(None);
        };
        if let Some(bridge) = &self.bridge {
            let headed = bridge.head_artifact_while(&digest, Instant::now() + ADMIN_IO, stopped);
            if stopped() {
                return Err(STOPPED.to_string());
            }
            return Ok(match headed {
                Ok(Some(present)) if present == size => {
                    let _ = touch_mtime(&cache_path);
                    Some(Published { digest, size })
                }
                Ok(_) => None,
                Err(e) => {
                    eprintln!("integrate: {e}");
                    None
                }
            });
        }
        let artifact_path = self.path_of(&digest);
        if let Err(e) = touch_mtime(&artifact_path)
            && e.kind() == std::io::ErrorKind::NotFound
        {
            return Ok(None);
        }
        if std::fs::metadata(&artifact_path).ok().map(|m| m.len()) != Some(size) {
            return Ok(None);
        }
        let _ = touch_mtime(&cache_path);
        Ok(Some(Published { digest, size }))
    }

    fn remember(&self, kind: &str, key: &str, published: &Published) {
        let path = self.cache_path(kind, key);
        let Some(parent) = path.parent() else {
            return;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
        let scratch = parent.join(unique("entry"));
        if std::fs::write(
            &scratch,
            format!("{} {}\n", published.digest, published.size),
        )
        .is_ok()
        {
            let _ = std::fs::rename(&scratch, &path);
        }
    }

    fn init_alternates_scratch(dir: &Path, mirror_objects: &Path) -> Result<(), String> {
        ran(
            crate::sources::controller_git()
                .args(["init", "-q", "--bare"])
                .arg(dir),
            "git init",
        )?;
        std::fs::create_dir_all(dir.join("objects/info")).ctx("alternates dir")?;
        std::fs::write(
            dir.join("objects/info/alternates"),
            [mirror_objects.as_os_str().as_bytes(), b"\n"].concat(),
        )
        .ctx("alternates")
    }

    fn bundle_from_dir(&self, dir: &Path, args: &[&str]) -> Result<PathBuf, String> {
        let out = self.scratch("bundle")?;
        let guard = Discard::file(&out);
        ran(
            crate::sources::controller_git()
                .arg("--git-dir")
                .arg(dir)
                .args(["bundle", "create", "-q"])
                .arg(&out)
                .args(args)
                .stdout(Stdio::null()),
            "git bundle create",
        )?;
        guard.keep();
        Ok(out)
    }

    fn make_bundle_held(
        &self,
        repo: &Path,
        refs: &[(&str, &str)],
        args: &[&str],
    ) -> Result<PathBuf, String> {
        let objects = ran(
            crate::sources::controller_git()
                .arg("--git-dir")
                .arg(repo)
                .args(["rev-parse", "--absolute-git-dir"]),
            "git rev-parse",
        )?;
        let objects = PathBuf::from(String::from_utf8_lossy(&objects).trim()).join("objects");
        let dir = self.scratch("refs")?;
        let _dir_guard = Discard::dir(&dir);
        Self::init_alternates_scratch(&dir, &objects)?;
        for (name, commit) in refs {
            ran(
                crate::sources::controller_git()
                    .arg("--git-dir")
                    .arg(&dir)
                    .args(["update-ref", name, commit]),
                "git update-ref",
            )?;
        }
        self.bundle_from_dir(&dir, args)
    }

    fn bundle(
        &self,
        repo: &Path,
        refs: &[(&str, &str)],
        args: &[&str],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let hold = crate::sources::hold_safe_mirror(repo).se()?;
        let made = self.make_bundle_held(repo, refs, args);
        drop(hold);
        self.put_file(&made?, stopped)
    }

    pub(super) fn delta_bundle(
        &self,
        repo: &Path,
        base: &str,
        candidate: &str,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if base == candidate {
            return Err("the candidate is the base: no delta to ship".to_string());
        }
        self.bundle(
            repo,
            &[("refs/gate/candidate", candidate)],
            &["refs/gate/candidate", &format!("^{base}")],
            stopped,
        )
    }

    pub(super) fn baseline_bundle(
        &self,
        repo: &Path,
        base: &str,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        if let Some(p) = self.cached("baseline", base, stopped)? {
            return Ok(p);
        }
        let published = self.bundle(
            repo,
            &[("refs/gate/base", base)],
            &["refs/gate/base"],
            stopped,
        )?;
        self.remember("baseline", base, &published);
        Ok(published)
    }

    fn prepare_mirror_view(
        mirror: Option<&Path>,
    ) -> Result<Option<(PathBuf, crate::sources::MirrorHold)>, String> {
        let Some(repo) = mirror else {
            return Ok(None);
        };
        let hold_unsafe = |e: spawn_core::port::WorkspaceError| {
            format!(
                "unsafe bare mirror: {}",
                bounded_diagnostic(&e.to_string(), 256)
            )
        };
        if let Err(e) = std::fs::symlink_metadata(repo)
            && e.kind() == std::io::ErrorKind::NotFound
        {
            if repo
                .parent()
                .and_then(|p| std::fs::symlink_metadata(p).ok())
                .is_some_and(|m| m.file_type().is_symlink())
            {
                drop(crate::sources::hold_safe_mirror(repo).map_err(hold_unsafe)?);
            }
            return Ok(None);
        }
        let hold = crate::sources::hold_safe_mirror(repo).map_err(hold_unsafe)?;
        if !matches!(std::fs::symlink_metadata(repo.join("shallow")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        let mirror_objects = std::fs::canonicalize(repo)
            .ctx("unsafe bare mirror: canonicalize")?
            .join("objects");
        let bytes = mirror_objects.as_os_str().as_bytes();
        if !bytes.starts_with(b"/")
            || bytes.contains(&b'\n')
            || bytes.contains(&b'\r')
            || bytes.contains(&b'\0')
        {
            return Err("unsafe bare mirror: mirror objects path cannot be represented safely in Git alternates".into());
        }
        Ok(Some((mirror_objects, hold)))
    }

    fn run_d6_bundle_attempt(
        &self,
        d6: &D6Export<'_>,
        targets: &[BorderRefTarget],
        args: &[&str],
        alternates_objects: Option<&Path>,
    ) -> Result<PathBuf, D6BundleAttemptError> {
        let dir = self
            .scratch("d6-refs")
            .map_err(D6BundleAttemptError::Fatal)?;
        let _dir_guard = Discard::dir(&dir);
        if let Some(objects) = alternates_objects {
            Self::init_alternates_scratch(&dir, objects).map_err(D6BundleAttemptError::Fatal)?;
        }
        GitBorderAdapter::new()
            .export_refs(d6.cas, Some(d6.ledger), &dir, targets)
            .ctx("export D6 border refs")
            .map_err(D6BundleAttemptError::Fatal)?;
        self.bundle_from_dir(&dir, args)
            .map_err(D6BundleAttemptError::BundleCreate)
    }

    fn export_d6_bundle(
        &self,
        d6: &D6Export<'_>,
        targets: &[BorderRefTarget],
        args: &[&str],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let mut alternates = Self::prepare_mirror_view(d6.mirror)?;
        let objects = alternates.as_ref().map(|(o, _)| o.as_path());
        let mut attempt = self.run_d6_bundle_attempt(d6, targets, args, objects);
        if matches!(&attempt, Err(D6BundleAttemptError::BundleCreate(_))) && alternates.is_some() {
            alternates = None;
            attempt = self.run_d6_bundle_attempt(d6, targets, args, None);
        }
        drop(alternates);
        let bundle = attempt.map_err(D6BundleAttemptError::into_message)?;
        self.put_file(&bundle, stopped)
    }

    #[cfg(test)]
    pub(super) fn controller_pack(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        key: Option<&str>,
        stopped: Stopped<'_>,
    ) -> Result<ControllerPack, String> {
        validate_scenarios_at(scenarios_at)?;
        let verified = verify_controller_gate_inputs(controller)?;
        self.pack_with_verified(controller, scenarios, scenarios_at, key, verified, stopped)
    }

    pub(super) fn controller_pack_publish(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        controller_commit: &str,
        scenarios_sha256: &str,
        stopped: Stopped<'_>,
    ) -> Result<ControllerPack, String> {
        validate_scenarios_at(scenarios_at)?;
        let verified = verify_controller_gate_inputs(controller)?;
        let key = encode_controller_pack_key(&ControllerKeyInputs {
            label: b"controller-pack-key-v4",
            controller,
            controller_commit,
            scenarios_at,
            scenarios_sha256,
            verified: Some(&verified),
        })?;
        self.pack_with_verified(
            controller,
            scenarios,
            scenarios_at,
            Some(&key),
            verified,
            stopped,
        )
    }

    fn pack_with_verified(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        key: Option<&str>,
        verified: VerifiedControllerGates,
        stopped: Stopped<'_>,
    ) -> Result<ControllerPack, String> {
        validate_scenarios_at(scenarios_at)?;
        let gate_requires = verified.gate_requires.clone();
        if let Some(key) = key
            && let Some(published) = self.cached("controller", key, stopped)?
        {
            return Ok(ControllerPack {
                published,
                gate_requires,
            });
        }
        let stage = self.scratch("pack")?;
        let _stage_guard = Discard::dir(&stage);
        let published = self.stage_verified_pack(
            controller,
            scenarios,
            scenarios_at,
            &stage,
            verified,
            stopped,
        )?;
        if let Some(key) = key {
            self.remember("controller", key, &published);
        }
        Ok(ControllerPack {
            published,
            gate_requires,
        })
    }

    fn stage_verified_pack(
        &self,
        controller: &Path,
        scenarios: &Path,
        scenarios_at: &Path,
        stage: &Path,
        verified: VerifiedControllerGates,
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let copy = |from: &Path, to: &Path| -> Result<(), String> {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).ctx(parent.display())?;
            }
            super::copy_tree(from, to).ctx(format_args!("copy {}", from.display()))
        };
        std::fs::create_dir_all(stage).ctx(stage.display())?;
        let mut members: Vec<PathBuf> = Vec::new();
        if let Some(scripts) = controller_scripts(controller)? {
            copy(&scripts, &stage.join("scripts"))?;
            members.push(PathBuf::from("scripts"));
        }
        if !scenarios.is_dir() {
            return Err(format!("{} is not a directory", scenarios.display()));
        }
        copy(scenarios, &stage.join(scenarios_at))?;
        members.push(scenarios_at.to_path_buf());
        if let Some((rel_path, mut lock)) = open_web_lock(controller)? {
            copy_open(&mut lock, &stage.join(rel_path))?;
            members.push(PathBuf::from(rel_path));
        }
        for slot in verified.slots {
            write_staged_file(
                &stage.join(slot.slot.relative),
                &slot.blob.bytes,
                slot.blob.mode & 0o777,
            )?;
            members.push(PathBuf::from(slot.slot.relative));
        }
        if let Some(manifest) = verified.manifest {
            let member = PathBuf::from("deploy/gate/pin-manifest.json");
            write_staged_file(&stage.join(&member), &manifest.bytes, manifest.mode & 0o777)?;
            members.push(member);
        }
        super::chmod_u_rwx(stage);
        members.sort();
        self.pack(stage, &members, stopped)
    }

    fn pack(
        &self,
        dir: &Path,
        members: &[PathBuf],
        stopped: Stopped<'_>,
    ) -> Result<Published, String> {
        let out = self.scratch("tar.gz")?;
        let guard = Discard::file(&out);
        Self::pack_tar_gz(dir, members, &out)?;
        let published = self.put_file(&out, stopped)?;
        guard.keep();
        Ok(published)
    }

    fn pack_tar_gz(dir: &Path, members: &[PathBuf], out: &Path) -> Result<(), String> {
        let out_file =
            std::fs::File::create(out).map_err(|e| format!("create {}: {e}", out.display()))?;
        let mut tar_child = Command::new("tar")
            .env_remove("TAR_OPTIONS")
            .args([
                "--format=pax",
                "--pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime",
                "--sort=name",
                "--mtime=@0",
                "--owner=0",
                "--group=0",
                "--numeric-owner",
                "--hard-dereference",
                "--exclude=.package-cache",
                "--exclude=.package-cache-mutate",
                "-C",
            ])
            .arg(dir)
            .args(["-cf", "-", "--"])
            .args(members)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run tar: {e}"))?;
        let tar_stdout = tar_child.stdout.take().ok_or("tar stdout pipe missing")?;
        let mut tar_stderr = tar_child.stderr.take().ok_or("tar stderr pipe missing")?;
        let gzip_child = match Command::new("gzip")
            .env_remove("GZIP")
            .args(["-n", "-c"])
            .stdin(Stdio::from(tar_stdout))
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = tar_child.wait();
                return Err(format!("cannot run gzip: {e}"));
            }
        };
        let (tar_err_res, gzip_res, tar_res) = std::thread::scope(|scope| {
            let h = scope.spawn(move || {
                let mut buf = Vec::new();
                (tar_stderr.read_to_end(&mut buf), buf)
            });
            let gzip_res = gzip_child.wait_with_output();
            let tar_res = tar_child.wait();
            (h.join(), gzip_res, tar_res)
        });
        let tar_status = tar_res.map_err(|e| format!("wait tar: {e}"))?;
        let tar_stderr_bytes = match tar_err_res {
            Ok((Ok(_), buf)) => buf,
            Ok((Err(e), _)) => return Err(format!("read tar stderr: {e}")),
            Err(_) => return Err("tar stderr reader panicked".to_string()),
        };
        let gzip_out = gzip_res.map_err(|e| format!("wait gzip: {e}"))?;
        if !tar_status.success() {
            return Err(format!(
                "tar failed ({tar_status}): {}",
                String::from_utf8_lossy(&tar_stderr_bytes).trim()
            ));
        }
        if !gzip_out.status.success() {
            return Err(format!(
                "gzip failed ({}): {}",
                gzip_out.status,
                String::from_utf8_lossy(&gzip_out.stderr).trim()
            ));
        }
        Ok(())
    }

    pub(super) fn registry_manifest(
        &self,
        cargo_home: &Path,
        stopped: Stopped<'_>,
    ) -> Result<RegistryManifest, String> {
        let registry =
            registry_sha256(cargo_home).map_err(|e| format!("{}: {e}", cargo_home.display()))?;
        let pack =
            if let Some(pack) = self.cached(Self::REGISTRY_PACK_CACHE_KIND, &registry, stopped)? {
                pack
            } else {
                let members: Vec<PathBuf> = ["git", "registry"]
                    .into_iter()
                    .filter(|n| cargo_home.join(n).is_dir())
                    .map(PathBuf::from)
                    .collect();
                if members.is_empty() {
                    return Err(format!(
                        "{} has neither registry/ nor git/",
                        cargo_home.display()
                    ));
                }
                let pack = self.pack(cargo_home, &members, stopped)?;
                self.remember(Self::REGISTRY_PACK_CACHE_KIND, &registry, &pack);
                pack
            };
        let manifest = RegistryManifest { registry, pack };
        let text = format!("{}\n", manifest.to_json());
        if let Some(bridge) = &self.bridge {
            bridge.put_manifest(text.as_bytes(), stopped)?;
            return Ok(manifest);
        }
        let scratch = self.scratch("manifest")?;
        std::fs::write(&scratch, text).map_err(|e| format!("{}: {e}", scratch.display()))?;
        std::fs::rename(&scratch, self.root.join(REGISTRY_MANIFEST))
            .map_err(|e| format!("{REGISTRY_MANIFEST}: {e}"))?;
        Ok(manifest)
    }
}

pub(super) fn registry_sha256(cargo_home: &Path) -> std::io::Result<String> {
    fn walk(dir: &Path, rel: &Path, files: &mut Vec<(Vec<u8>, PathBuf)>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = rel.join(entry.file_name());
            if kind.is_dir() {
                walk(&entry.path(), &name, files)?;
            } else if kind.is_file()
                && !TREE_SKIP_REGISTRY
                    .iter()
                    .any(|s| entry.file_name().as_bytes() == s.as_bytes())
            {
                files.push((name.as_os_str().as_bytes().to_vec(), entry.path()));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    for top in ["git", "registry"] {
        let dir = cargo_home.join(top);
        if dir.is_dir() {
            walk(&dir, Path::new(top), &mut files)?;
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Sha256::new();
    for (relative, path) in files {
        let (digest, _) = hash_file(&path)?;
        all.update(digest.as_bytes());
        all.update(b"  ");
        all.update(&relative);
        all.update(b"\n");
    }
    Ok(hex(&all.finalize()))
}

pub(super) fn toolchain_channel(controller: &Path) -> Result<Option<String>, String> {
    let Some(mut file) = open_regular_within(controller, &["rust-toolchain.toml"])? else {
        return Ok(None);
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", controller.join("rust-toolchain.toml").display()))?;
    Ok(text.lines().find_map(|line| {
        let val = line
            .trim()
            .strip_prefix("channel")?
            .trim()
            .strip_prefix('=')?
            .trim()
            .trim_matches('"')
            .trim();
        (!val.is_empty()).then(|| val.to_string())
    }))
}

#[derive(Debug, Clone, Copy)]
struct GateSlot {
    components: &'static [&'static str],
    relative: &'static str,
    named_arch: Option<GateTargetArch>,
}

const GATE_SLOTS: [GateSlot; 3] = [
    GateSlot {
        components: &["bin", "spawn-gate"],
        relative: "bin/spawn-gate",
        named_arch: None,
    },
    GateSlot {
        components: &["bin", "spawn-gate-linux-x86_64"],
        relative: "bin/spawn-gate-linux-x86_64",
        named_arch: Some(GateTargetArch::X86_64),
    },
    GateSlot {
        components: &["bin", "spawn-gate-linux-aarch64"],
        relative: "bin/spawn-gate-linux-aarch64",
        named_arch: Some(GateTargetArch::Aarch64),
    },
];

const GATE_PIN_MANIFEST: [&str; 3] = ["deploy", "gate", "pin-manifest.json"];
const WEB_LOCKS: [(&str, [&str; 2]); 2] = [
    ("web/package-lock.json", ["web", "package-lock.json"]),
    ("web/pnpm-lock.yaml", ["web", "pnpm-lock.yaml"]),
];

fn open_web_lock(controller: &Path) -> Result<Option<(&'static str, std::fs::File)>, String> {
    for (rel_path, parts) in WEB_LOCKS {
        if let Some(file) = open_regular_within(controller, &parts)? {
            return Ok(Some((rel_path, file)));
        }
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GateTargetOs {
    Linux,
    MacOs,
}

impl GateTargetOs {
    fn holds_value(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOs => "macos",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum GateTargetArch {
    X86_64,
    Aarch64,
}

impl GateTargetArch {
    fn holds_value(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PackedGateTarget {
    pub(crate) os: GateTargetOs,
    pub(crate) arch: GateTargetArch,
}

const GATE_HEADER_PROBE: usize = 64;
const MAX_GATE_SLOT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GATE_PIN_MANIFEST_BYTES: u64 = 64 * 1024;
const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELFDATA2MSB: u8 = 2;
const EM_386: u16 = 3;
const EM_ARM: u16 = 40;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const MH_MAGIC: u32 = 0x_feed_face;
const MH_CIGAM: u32 = 0x_face_feed;
const MH_MAGIC_64: u32 = 0x_feed_facf;
const MH_CIGAM_64: u32 = 0xcffa_edfe;
const FAT_MAGIC_BE: [u8; 4] = [0xca, 0xfe, 0xba, 0xbe];
const CPU_TYPE_X86: u32 = 7;
const CPU_TYPE_X86_64: u32 = 0x_0100_0007;
const CPU_TYPE_ARM: u32 = 12;
const CPU_TYPE_ARM64: u32 = 0x_0100_000c;

pub(crate) fn parse_packed_gate_target(header: &[u8]) -> Result<PackedGateTarget, String> {
    if header.len() < 20 {
        return Err(format!(
            "packed spawn-gate header is only {} bytes; need at least 20",
            header.len()
        ));
    }
    if header[..4] == [0x7f, b'E', b'L', b'F'] {
        return parse_elf_gate_target(header);
    }
    parse_macho_gate_target(header)
}

fn parse_elf_gate_target(h: &[u8]) -> Result<PackedGateTarget, String> {
    if h[4] != ELFCLASS64 {
        return Err(match h[4] {
            ELFCLASS32 => "a 32-bit ELF spawn-gate is not a supported remote target".into(),
            other => format!("unsupported ELF class {other} in packed spawn-gate"),
        });
    }
    if h[5] != ELFDATA2LSB {
        return Err(match h[5] {
            ELFDATA2MSB => "a big-endian ELF spawn-gate is not a supported remote target".into(),
            other => format!("unsupported ELF data encoding {other} in packed spawn-gate"),
        });
    }
    let arch = match u16::from_le_bytes([h[18], h[19]]) {
        EM_X86_64 => GateTargetArch::X86_64,
        EM_AARCH64 => GateTargetArch::Aarch64,
        EM_386 => {
            return Err("a 32-bit x86 (EM_386) spawn-gate is not a supported remote target".into());
        }
        EM_ARM => {
            return Err("a 32-bit Arm (EM_ARM) spawn-gate is not a supported remote target".into());
        }
        other => {
            return Err(format!(
                "unsupported ELF machine {other} in packed spawn-gate"
            ));
        }
    };
    Ok(PackedGateTarget {
        os: GateTargetOs::Linux,
        arch,
    })
}

fn macho_u32(h: &[u8], at: usize, big_endian: bool) -> u32 {
    let b = [h[at], h[at + 1], h[at + 2], h[at + 3]];
    if big_endian {
        u32::from_be_bytes(b)
    } else {
        u32::from_le_bytes(b)
    }
}

fn macho_arch(cpu: u32, fat: bool) -> Result<GateTargetArch, String> {
    match cpu {
        CPU_TYPE_X86_64 => Ok(GateTargetArch::X86_64),
        CPU_TYPE_ARM64 => Ok(GateTargetArch::Aarch64),
        CPU_TYPE_X86 | CPU_TYPE_ARM if fat => {
            Err("a fat Mach-O spawn-gate contains a 32-bit slice; unsupported".into())
        }
        CPU_TYPE_X86 => {
            Err("a 32-bit x86 Mach-O spawn-gate is not a supported remote target".into())
        }
        CPU_TYPE_ARM => {
            Err("a 32-bit Arm Mach-O spawn-gate is not a supported remote target".into())
        }
        other if fat => Err(format!("unsupported fat Mach-O cputype 0x{other:08x}")),
        other => Err(format!(
            "unsupported Mach-O cputype 0x{other:08x} in packed spawn-gate"
        )),
    }
}

fn parse_macho_gate_target(h: &[u8]) -> Result<PackedGateTarget, String> {
    if h[..4] == FAT_MAGIC_BE {
        let nfat = u32::from_be_bytes([h[4], h[5], h[6], h[7]]) as usize;
        if nfat == 0 {
            return Err("a fat Mach-O spawn-gate declares zero slices".into());
        }
        let needed = nfat
            .checked_mul(20)
            .ok_or("fat Mach-O slice count overflow")?
            .checked_add(8)
            .ok_or("fat Mach-O header length overflow")?;
        if h.len() < needed {
            return Err(format!(
                "fat Mach-O spawn-gate header is truncated: {} bytes, need {needed} for {nfat} slices",
                h.len()
            ));
        }
        let mut arch: Option<GateTargetArch> = None;
        for i in 0..nfat {
            let slice = macho_arch(macho_u32(h, 8 + i * 20, true), true)?;
            if arch.is_some_and(|seen| seen != slice) {
                return Err(
                    "a universal (multi-arch) spawn-gate cannot be constrained by the single \
                     bin/spawn-gate slot; ship bin/spawn-gate-<os>-<arch> with selection"
                        .to_string(),
                );
            }
            arch = Some(slice);
        }
        return Ok(PackedGateTarget {
            os: GateTargetOs::MacOs,
            arch: arch.expect("nfat is non-zero"),
        });
    }
    let (big_endian, is_64) = match u32::from_le_bytes([h[0], h[1], h[2], h[3]]) {
        MH_MAGIC_64 => (false, true),
        MH_MAGIC => (false, false),
        MH_CIGAM_64 => (true, true),
        MH_CIGAM => (true, false),
        other => {
            return Err(format!(
                "packed spawn-gate has unknown executable magic 0x{other:08x} \
                 (not an ELF or Mach-O header)"
            ));
        }
    };
    let header_len = if is_64 { 32 } else { 28 };
    if h.len() < header_len {
        return Err(format!(
            "Mach-O spawn-gate header is truncated: {} bytes, need {header_len}",
            h.len()
        ));
    }
    Ok(PackedGateTarget {
        os: GateTargetOs::MacOs,
        arch: macho_arch(macho_u32(h, 4, big_endian), false)?,
    })
}

fn gate_target_requires(target: PackedGateTarget) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("os".to_string(), target.os.holds_value().to_string()),
        ("arch".to_string(), target.arch.holds_value().to_string()),
    ])
}

#[derive(Debug, Clone)]
struct GatePin {
    sha256: String,
    size: u64,
}

const GATE_PIN_MANIFEST_SCALARS: [(&str, &str); 6] = [
    ("repo", "thinkseek/spawn-gate"),
    ("version", "v0.3.0"),
    (
        "release_url",
        "https://github.com/thinkseek/spawn-gate/releases/tag/v0.3.0",
    ),
    ("commit_sha", "ca45fbf026bb5eb2c70bd2e63b9a6fa81bb69ae6"),
    ("tag_object_sha", "c15794339b58ec0ffa97a5c67b2f13f10743f9ff"),
    ("linking", "static-musl"),
];
const GATE_PIN_MANIFEST_TOP_KEYS: [&str; 7] = [
    "repo",
    "version",
    "release_url",
    "commit_sha",
    "tag_object_sha",
    "linking",
    "assets",
];
const GATE_PIN_PLATFORMS: [&str; 2] = ["linux-x86_64", "linux-aarch64"];
const GATE_PIN_TOOLS: [&str; 2] = ["spawn-gate", "spawn-check"];

fn require_exact_keys(
    obj: &serde_json::Map<String, Value>,
    keys: &[&str],
    label: &str,
) -> Result<(), String> {
    if obj.len() != keys.len() || keys.iter().any(|k| !obj.contains_key(*k)) {
        return Err(format!("{label} must be exactly {keys:?}"));
    }
    Ok(())
}

fn parse_gate_pin_manifest(bytes: &[u8]) -> Result<BTreeMap<GateTargetArch, GatePin>, String> {
    let manifest = "deploy/gate/pin-manifest.json";
    let document: Value =
        serde_json::from_slice(bytes).map_err(|e| format!("{manifest} is not valid JSON: {e}"))?;
    let object = document.as_object().ok_or_else(|| {
        format!(
            "{manifest}: top-level value must be a JSON object with exactly the seven pinned keys"
        )
    })?;
    require_exact_keys(
        object,
        &GATE_PIN_MANIFEST_TOP_KEYS,
        &format!("{manifest}: top-level keys"),
    )?;
    for (key, expected) in GATE_PIN_MANIFEST_SCALARS {
        match object.get(key).and_then(Value::as_str) {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return Err(format!(
                    "{manifest}: {key} must equal {expected:?} (got {actual:?})"
                ));
            }
            None => {
                return Err(format!(
                    "{manifest}: {key} must be the pinned string {expected:?}"
                ));
            }
        }
    }
    let assets = object
        .get("assets")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{manifest}: missing object \"assets\""))?;
    require_exact_keys(
        assets,
        &GATE_PIN_PLATFORMS,
        &format!("{manifest}: assets keys"),
    )?;
    let mut pins = BTreeMap::new();
    let mut seen_digests = BTreeSet::new();
    for (platform, arch) in [
        ("linux-x86_64", GateTargetArch::X86_64),
        ("linux-aarch64", GateTargetArch::Aarch64),
    ] {
        let p_obj = assets
            .get(platform)
            .and_then(Value::as_object)
            .ok_or_else(|| format!("{manifest}: assets.{platform} must be a JSON object"))?;
        require_exact_keys(
            p_obj,
            &GATE_PIN_TOOLS,
            &format!("{manifest}: assets.{platform} keys"),
        )?;
        for tool in GATE_PIN_TOOLS {
            let pin = parse_gate_pin_entry(
                manifest,
                platform,
                tool,
                p_obj.get(tool).expect("closed tool key"),
                &mut seen_digests,
            )?;
            if tool == "spawn-gate" {
                pins.insert(arch, pin);
            }
        }
    }
    Ok(pins)
}

fn parse_gate_pin_entry(
    manifest: &str,
    platform: &str,
    tool: &str,
    pin: &Value,
    seen_digests: &mut BTreeSet<String>,
) -> Result<GatePin, String> {
    let prefix = format!("{manifest}: assets.{platform}.{tool}");
    let obj = pin
        .as_object()
        .ok_or_else(|| format!("{prefix} must be a JSON object"))?;
    require_exact_keys(obj, &["sha256", "size"], &format!("{prefix} pin keys"))?;
    let sha256 = obj
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{prefix}.sha256 must be a string"))?;
    if !crate::sources::is_lower_hex(sha256, 64) {
        return Err(format!(
            "{prefix}.sha256 must be 64 lowercase hex characters"
        ));
    }
    if sha256.bytes().collect::<BTreeSet<u8>>().len() <= 1 {
        return Err(format!(
            "{prefix}.sha256 is a repeated-character placeholder"
        ));
    }
    let size = obj
        .get("size")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{prefix}.size must be a positive integer"))?;
    if size == 0 {
        return Err(format!("{prefix}.size must be positive"));
    }
    if !seen_digests.insert(sha256.to_string()) {
        return Err(format!(
            "{prefix}.sha256 duplicates another asset pin; all four digests must be pairwise distinct"
        ));
    }
    Ok(GatePin {
        sha256: sha256.to_string(),
        size,
    })
}

struct VerifiedBlob {
    mode: u32,
    bytes: Vec<u8>,
    digest: String,
    size: u64,
}

impl VerifiedBlob {
    fn key_desc(&self) -> (u32, u64, &str) {
        (self.mode, self.size, &self.digest)
    }
}

struct VerifiedSlot {
    slot: GateSlot,
    target: PackedGateTarget,
    blob: VerifiedBlob,
}

struct VerifiedControllerGates {
    slots: Vec<VerifiedSlot>,
    manifest: Option<VerifiedBlob>,
    gate_requires: Option<BTreeMap<String, String>>,
}

fn aggregate_gate_requires(
    slots: &[VerifiedSlot],
) -> Result<Option<BTreeMap<String, String>>, String> {
    if slots.is_empty() {
        return Ok(None);
    }
    for s in slots {
        let mode = s.blob.mode & 0o777;
        if mode & 0o111 == 0 {
            return Err(format!(
                "{}: gate slot is present but not executable (mode {mode:04o}); the node resolver rejects non-executable slots",
                s.slot.relative
            ));
        }
        if let Some(named_arch) = s.slot.named_arch
            && (s.target.os != GateTargetOs::Linux || s.target.arch != named_arch)
        {
            return Err(format!(
                "{}: the slot filename names linux-{} but its header is {}/{}",
                s.slot.relative,
                named_arch.holds_value(),
                s.target.os.holds_value(),
                s.target.arch.holds_value()
            ));
        }
    }
    let describe = || {
        slots
            .iter()
            .map(|s| {
                format!(
                    "{}={}/{}",
                    s.slot.relative,
                    s.target.os.holds_value(),
                    s.target.arch.holds_value()
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let oses: BTreeSet<GateTargetOs> = slots.iter().map(|s| s.target.os).collect();
    let arches: BTreeSet<GateTargetArch> = slots.iter().map(|s| s.target.arch).collect();
    if oses.len() > 1 {
        return Err(format!(
            "controller gate slots mix operating systems ({}); a generation must target one OS family",
            describe()
        ));
    }
    let os = *oses.iter().next().expect("slots is non-empty");
    match os {
        GateTargetOs::Linux => {
            let has = |a| slots.iter().any(|s| s.slot.named_arch == Some(a));
            if has(GateTargetArch::X86_64) && has(GateTargetArch::Aarch64) {
                Ok(Some(BTreeMap::from([(
                    "os".to_string(),
                    "linux".to_string(),
                )])))
            } else if arches.len() >= 2 {
                Err(format!(
                    "controller gate slots span multiple Linux architectures without the complete \
                     executable named pair bin/spawn-gate-linux-x86_64 and \
                     bin/spawn-gate-linux-aarch64; Linux-wide placement requires both named slots ({})",
                    describe()
                ))
            } else {
                Ok(Some(gate_target_requires(PackedGateTarget {
                    os,
                    arch: *arches.iter().next().expect("slots is non-empty"),
                })))
            }
        }
        GateTargetOs::MacOs if arches.len() == 1 => {
            Ok(Some(gate_target_requires(PackedGateTarget {
                os,
                arch: *arches.iter().next().expect("slots is non-empty"),
            })))
        }
        GateTargetOs::MacOs => Err(format!(
            "controller gate slots mix macOS architectures ({}); a generation must target one architecture",
            describe()
        )),
    }
}

fn verify_controller_gate_inputs(controller: &Path) -> Result<VerifiedControllerGates, String> {
    let mut slots = Vec::new();
    for slot in GATE_SLOTS {
        let shown = controller.join(slot.relative);
        if let Some(blob) =
            read_verified_blob(controller, slot.components, &shown, MAX_GATE_SLOT_BYTES)?
        {
            let target =
                parse_packed_gate_target(&blob.bytes[..blob.bytes.len().min(GATE_HEADER_PROBE)])
                    .map_err(|why| {
                        format!(
                            "{}: cannot determine the packaged spawn-gate target: {why}",
                            shown.display()
                        )
                    })?;
            slots.push(VerifiedSlot { slot, target, blob });
        }
    }
    let manifest_path = controller.join("deploy/gate/pin-manifest.json");
    let manifest = read_verified_blob(
        controller,
        &GATE_PIN_MANIFEST,
        &manifest_path,
        MAX_GATE_PIN_MANIFEST_BYTES,
    )?;
    if let Some(ref m) = manifest {
        let pins = parse_gate_pin_manifest(&m.bytes)?;
        for s in slots.iter().filter(|s| s.slot.named_arch.is_some()) {
            let arch = s.slot.named_arch.expect("named slot");
            let pin = pins.get(&arch).ok_or_else(|| {
                format!(
                    "{}: pin manifest has no {} spawn-gate pin",
                    s.slot.relative,
                    arch.holds_value()
                )
            })?;
            if s.blob.size != pin.size || s.blob.digest != pin.sha256 {
                return Err(format!(
                    "{}: staged named slot bytes do not match the protected pin for {} \
                     (staged sha256={} size={}; pin sha256={} size={})",
                    s.slot.relative,
                    arch.holds_value(),
                    s.blob.digest,
                    s.blob.size,
                    pin.sha256,
                    pin.size
                ));
            }
        }
    } else if slots.iter().any(|s| s.slot.named_arch.is_some()) {
        let names = slots
            .iter()
            .filter(|s| s.slot.named_arch.is_some())
            .map(|s| s.slot.relative)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "controller pack carries named gate slots ({names}) but no regular deploy/gate/pin-manifest.json; \
             named slots require the protected pin manifest and exact size/SHA verification"
        ));
    }
    let gate_requires = aggregate_gate_requires(&slots)?;
    if slots.is_empty() {
        return Err(controller_gate_bin_missing_diagnostic(controller));
    }
    Ok(VerifiedControllerGates {
        slots,
        manifest,
        gate_requires,
    })
}

fn controller_gate_bin_missing_diagnostic(controller: &Path) -> String {
    format!(
        "controller pack for {} carries no gate binary: none of \
         bin/spawn-gate, bin/spawn-gate-linux-x86_64 or \
         bin/spawn-gate-linux-aarch64 is present as a readable executable slot. \
         A remote node unpacks this pack and its gate exits 3 within seconds \
         because it has no spawn-gate runner (the vague remote `exit 3` root \
         cause). Build the controller generation with `deploy/controller.sh \
         build` (it stages the per-arch slots via scripts/rsi/gate-fetch.sh) \
         or point the integrator at a controller checkout whose bin/ holds the \
         slots. SPAWN_GATE_BIN only pins the controller-host local gate and \
         is deliberately never forwarded to a node grant.",
        controller.display()
    )
}

fn read_verified_blob(
    controller: &Path,
    components: &[&str],
    shown: &Path,
    max_bytes: u64,
) -> Result<Option<VerifiedBlob>, String> {
    let Some(mut file) = open_regular_within(controller, components)? else {
        return Ok(None);
    };
    let meta = file.metadata().ctx(shown.display())?;
    if meta.len() > max_bytes {
        return Err(format!(
            "{}: exceeds maximum allowed size of {max_bytes} bytes ({} bytes)",
            shown.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::new();
    std::io::Read::take(&mut file, max_bytes + 1)
        .read_to_end(&mut bytes)
        .ctx(shown.display())?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "{}: exceeds maximum allowed size of {max_bytes} bytes",
            shown.display()
        ));
    }
    let (digest, size) = hash_reader(&mut &bytes[..]).ctx(shown.display())?;
    Ok(Some(VerifiedBlob {
        mode: meta.mode() & 0o7777,
        bytes,
        digest,
        size,
    }))
}

#[cfg(test)]
pub(super) fn web_lock(controller: &Path) -> Result<Option<String>, String> {
    let Some((rel_path, mut file)) = open_web_lock(controller)? else {
        return Ok(None);
    };
    hash_reader(&mut file)
        .map(|(digest, _)| Some(digest))
        .map_err(|e| format!("{}: {e}", controller.join(rel_path).display()))
}

fn controller_scripts(controller: &Path) -> Result<Option<PathBuf>, String> {
    let scripts = controller.join("scripts");
    match std::fs::symlink_metadata(&scripts) {
        Ok(m) if m.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link: not followed",
            scripts.display()
        )),
        Ok(m) if m.is_dir() => Ok(Some(scripts)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", scripts.display())),
    }
}

pub(super) fn open_regular_within(
    root: &Path,
    components: &[&str],
) -> Result<Option<std::fs::File>, String> {
    use rustix::fs::{Mode, OFlags};
    let Some((last, parents)) = components.split_last() else {
        return Err(format!("{}: no file named", root.display()));
    };
    let mut path = root.to_path_buf();
    let mut dir = rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("{}: {e}", root.display()))?;
    for part in parents {
        path.push(part);
        dir = match rustix::fs::openat(
            &dir,
            *part,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(next) => next,
            Err(e) => return unopened(&path, e),
        };
    }
    path.push(last);
    let file = match rustix::fs::openat(
        &dir,
        *last,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(opened) => std::fs::File::from(opened),
        Err(e) => return unopened(&path, e),
    };
    if !file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?
        .file_type()
        .is_file()
    {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(Some(file))
}

fn unopened(path: &Path, error: rustix::io::Errno) -> Result<Option<std::fs::File>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link: not followed",
            path.display()
        )),
        Ok(m) if error == rustix::io::Errno::NOTDIR && !m.is_dir() => Ok(None),
        Err(missing)
            if error == rustix::io::Errno::NOENT
                && missing.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        _ => Err(format!("{}: {error}", path.display())),
    }
}

fn copy_open(file: &mut std::fs::File, to: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let fail = |e: std::io::Error| format!("{}: {e}", to.display());
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    let mode = file.metadata().map_err(fail)?.mode() & 0o777;
    let mut out = std::fs::File::create(to).map_err(fail)?;
    std::io::copy(file, &mut out).map_err(fail)?;
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(mode)).map_err(fail)
}

fn key_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_be_bytes());
    hasher.update(bytes);
}

fn append_key_file_record(key: &mut Sha256, label: &[u8], descriptor: Option<(u32, u64, &str)>) {
    key_field(key, label);
    match descriptor {
        None => key_field(key, b"absent"),
        Some((mode, size, digest)) => {
            key_field(
                key,
                format!("present\0{mode:o}\0{size}\0{digest}").as_bytes(),
            );
        }
    }
}

fn file_key_desc(file: &mut std::fs::File, shown: &Path) -> Result<(u32, u64, String), String> {
    let mode = file.metadata().ctx(shown.display())?.mode() & 0o7777;
    let (digest, size) = hash_reader(file).ctx(shown.display())?;
    Ok((mode, size, digest))
}

struct ControllerKeyInputs<'a> {
    label: &'static [u8],
    controller: &'a Path,
    controller_commit: &'a str,
    scenarios_at: &'a Path,
    scenarios_sha256: &'a str,
    verified: Option<&'a VerifiedControllerGates>,
}

fn append_verified_or_file(
    key: &mut Sha256,
    label: &[u8],
    controller: &Path,
    components: &[&str],
    rel: &str,
    verified_blob: (bool, Option<&VerifiedBlob>),
) -> Result<(), String> {
    if verified_blob.0 {
        append_key_file_record(key, label, verified_blob.1.map(VerifiedBlob::key_desc));
    } else if let Some(mut f) = open_regular_within(controller, components)? {
        let (m, s, d) = file_key_desc(&mut f, &controller.join(rel))?;
        append_key_file_record(key, label, Some((m, s, &d)));
    } else {
        append_key_file_record(key, label, None);
    }
    Ok(())
}

fn encode_controller_pack_key(inputs: &ControllerKeyInputs<'_>) -> Result<String, String> {
    let mut key = Sha256::new();
    key_field(&mut key, inputs.label);
    key_field(&mut key, inputs.controller_commit.as_bytes());
    key_field(&mut key, inputs.scenarios_at.as_os_str().as_bytes());
    key_field(&mut key, inputs.scenarios_sha256.as_bytes());
    if let Some(scripts) = controller_scripts(inputs.controller)? {
        key_field(&mut key, b"scripts:present");
        key_field(
            &mut key,
            pack_tree_digest(&scripts, Path::new("scripts"))?.as_bytes(),
        );
    } else {
        key_field(&mut key, b"scripts:absent");
    }
    // `scenarios_sha256` (hashed once by the caller) already identifies the scenarios tree.
    if let Some((rel_path, mut lock)) = open_web_lock(inputs.controller)? {
        let (mode, size, digest) = file_key_desc(&mut lock, &inputs.controller.join(rel_path))?;
        key_field(&mut key, b"web-lock:present");
        key_field(
            &mut key,
            format!("{rel_path}\0{mode:o}\0{size}\0{digest}").as_bytes(),
        );
    } else {
        key_field(&mut key, b"web-lock:absent");
    }
    let has_verified = inputs.verified.is_some();
    for slot in GATE_SLOTS {
        let blob = inputs.verified.and_then(|v| {
            v.slots
                .iter()
                .find(|c| c.slot.relative == slot.relative)
                .map(|s| &s.blob)
        });
        append_verified_or_file(
            &mut key,
            format!("gate-slot:{}", slot.relative).as_bytes(),
            inputs.controller,
            slot.components,
            slot.relative,
            (has_verified, blob),
        )?;
    }
    append_verified_or_file(
        &mut key,
        b"gate-manifest:deploy/gate/pin-manifest.json",
        inputs.controller,
        &GATE_PIN_MANIFEST,
        "deploy/gate/pin-manifest.json",
        (
            has_verified,
            inputs.verified.and_then(|v| v.manifest.as_ref()),
        ),
    )?;
    Ok(hex(&key.finalize()))
}

#[cfg(test)]
pub(super) fn controller_pack_key(
    controller: &Path,
    controller_commit: &str,
    _scenarios: &Path,
    scenarios_at: &Path,
    scenarios_sha256: &str,
) -> Result<String, String> {
    encode_controller_pack_key(&ControllerKeyInputs {
        label: b"controller-pack-key-v4",
        controller,
        controller_commit,
        scenarios_at,
        scenarios_sha256,
        verified: None,
    })
}

#[cfg(test)]
pub(super) fn controller_pack_key_legacy_v3(
    controller: &Path,
    controller_commit: &str,
    _scenarios: &Path,
    scenarios_at: &Path,
    scenarios_sha256: &str,
) -> Result<String, String> {
    encode_controller_pack_key(&ControllerKeyInputs {
        label: b"controller-pack-key-v3",
        controller,
        controller_commit,
        scenarios_at,
        scenarios_sha256,
        verified: None,
    })
}

/// Digest a path and its subtree by `(len, mode, mtime, ino)` only -- never file content.
fn metadata_fingerprint(path: &Path, hasher: &mut Sha256) {
    hasher.update(path.as_os_str().as_bytes());
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            hasher.update(meta.len().to_le_bytes());
            hasher.update(meta.mode().to_le_bytes());
            hasher.update(meta.mtime().to_le_bytes());
            hasher.update(meta.mtime_nsec().to_le_bytes());
            hasher.update(meta.ino().to_le_bytes());
            if meta.is_dir()
                && let Ok(entries) = std::fs::read_dir(path)
            {
                let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                children.sort();
                for child in &children {
                    metadata_fingerprint(child, hasher);
                }
            }
        }
        Err(_) => {
            hasher.update(b"missing");
        }
    }
}

/// Metadata-only fingerprint of every controller-pack input: `(controller_commit, file
/// mtime/size/ino)` for the scenarios, scripts, gate slots, manifest and web lock.
fn pack_fingerprint(
    controller: &Path,
    scenarios: &Path,
    controller_commit: &str,
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(b"controller-pack-fingerprint-v1");
    hasher.update(controller_commit.as_bytes());
    metadata_fingerprint(scenarios, &mut hasher);
    match controller_scripts(controller)? {
        Some(scripts) => metadata_fingerprint(&scripts, &mut hasher),
        None => {
            hasher.update(b"scripts:absent");
        }
    }
    for slot in GATE_SLOTS {
        metadata_fingerprint(&controller.join(slot.relative), &mut hasher);
    }
    metadata_fingerprint(
        &controller.join("deploy/gate/pin-manifest.json"),
        &mut hasher,
    );
    if let Some((rel_path, _lock)) = open_web_lock(controller)? {
        metadata_fingerprint(&controller.join(rel_path), &mut hasher);
    }
    Ok(hex(&hasher.finalize()))
}

fn pack_tree_digest(root: &Path, label: &Path) -> Result<String, String> {
    fn collect(path: &Path, rel: &Path, out: &mut Vec<(Vec<u8>, Vec<u8>)>) -> Result<(), String> {
        let fail = |e: std::io::Error| format!("{}: {e}", path.display());
        let meta = std::fs::symlink_metadata(path).map_err(fail)?;
        let (kind, mode) = (meta.file_type(), meta.mode() & 0o7777);
        let record = if kind.is_symlink() {
            [
                b"link\0".as_slice(),
                std::fs::read_link(path)
                    .map_err(fail)?
                    .as_os_str()
                    .as_bytes(),
            ]
            .concat()
        } else if kind.is_file() {
            let (digest, size) = hash_file(path).map_err(fail)?;
            format!("file\0{mode:o}\0{size}\0{digest}").into_bytes()
        } else if kind.is_dir() {
            format!("dir\0{mode:o}").into_bytes()
        } else {
            return Err(format!(
                "{} is neither a file, a directory nor a link",
                path.display()
            ));
        };
        out.push((rel.as_os_str().as_bytes().to_vec(), record));
        if kind.is_dir() {
            for entry in std::fs::read_dir(path).map_err(fail)? {
                let entry = entry.map_err(fail)?;
                let name = entry.file_name();
                if TREE_SKIP_REGISTRY
                    .iter()
                    .any(|s| name.as_bytes() == s.as_bytes())
                {
                    continue;
                }
                collect(&entry.path(), &rel.join(&name), out)?;
            }
        }
        Ok(())
    }
    let mut entries = Vec::new();
    collect(root, label, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Sha256::new();
    for (rel, rec) in entries {
        key_field(&mut all, &rel);
        key_field(&mut all, &rec);
    }
    Ok(hex(&all.finalize()))
}

pub(super) fn job_id(prefix: &str, candidate: &str) -> String {
    let mut random = [0u8; 8];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut random));
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let tail: String = random
        .iter()
        .map(|b| char::from(alphabet[usize::from(*b) % alphabet.len()]))
        .collect();
    let head: String = candidate
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect::<String>()
        .to_ascii_lowercase();
    format!("{prefix}-{head}-{tail}")
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct GateJob {
    pub(super) kind: RemoteJobKind,
    pub(super) job_id: String,
    pub(super) judging_id: Option<String>,
    pub(super) task_id: Option<i64>,
    pub(super) priority: Option<i32>,
    pub(super) repo: String,
    pub(super) inputs: Value,
    pub(super) env: BTreeMap<String, String>,
    pub(super) artifacts: Vec<ArtifactUrl>,
    pub(super) requires: BTreeMap<String, String>,
    pub(super) required_labels: Vec<String>,
}

/// Fallback per-gate L0 host headroom slice when active nodes do not yet
/// advertise `spec.l0_headroom_mb` (mirrors `spawn-node` `resolveL0Budget` via
/// the shared Cairn SSOT `spec/cairn/l0_budget.ca`).
const DEFAULT_L0_TMPFS_HEADROOM_MB: i64 = 4_096;

impl GateJob {
    #[cfg(test)]
    pub(super) fn spec_with_tmpfs_mb(&self, tmpfs_mb: i64) -> RemoteJobSpec {
        self.spec_with_tmpfs_mb_and_headroom(tmpfs_mb, DEFAULT_L0_TMPFS_HEADROOM_MB)
    }

    pub(super) fn spec_with_tmpfs_mb_and_headroom(
        &self,
        tmpfs_mb: i64,
        headroom_mb: i64,
    ) -> RemoteJobSpec {
        // Fit against mounted usable MiB so grants right above `headroom_mb`
        // never abort with `usable < SPAWN_GATE_MIN_FREE_GB`.
        let mut inputs = json!({"repo": self.repo});
        for field in super::inputs::FIELDS {
            inputs[field] = self.inputs.get(field).cloned().unwrap_or(Value::Null);
        }
        let mut env = self.env.clone();
        let default_floor_gb = NODE_MIN_FREE_GB.parse::<i64>().unwrap_or(8);
        let fitted_floor_gb =
            spawn_core::l0_budget::fitted_min_free_gb(tmpfs_mb, headroom_mb, default_floor_gb);
        env.insert(
            "SPAWN_GATE_MIN_FREE_GB".to_string(),
            fitted_floor_gb.to_string(),
        );
        RemoteJobSpec {
            job_id: self.job_id.clone(),
            kind: self.kind,
            cell_id: None,
            priority: self.priority,
            judging_id: self.judging_id.clone(),
            mission_id: None,
            task_id: self.task_id,
            spec: json!({
                "timeout_s": GATE_TIMEOUT_S,
                "inputs": inputs,
                "env": env,
                "artifact_urls": self.artifacts,
                "requires": self.requires,
            }),
            requires: self.requires.clone(),
            cost: BTreeMap::from([
                ("gate_sandbox".to_string(), 1),
                ("tmpfs_mb".to_string(), tmpfs_mb),
            ]),
            base_commit: self.inputs["base"].as_str().map(str::to_string),
            max_attempts: Some(DEFAULT_GATE_MAX_ATTEMPTS),
            queue_wait_ms: None,
            attended_on: None,
            required_labels: self.required_labels.clone(),
        }
    }
}

#[cfg(test)]
pub(super) fn adaptive_gate_tmpfs_mb(samples: &[GateTmpfsSample]) -> i64 {
    adaptive_gate_tmpfs_mb_for(samples, DEFAULT_L0_TMPFS_HEADROOM_MB)
}

pub(super) fn adaptive_gate_tmpfs_mb_for(samples: &[GateTmpfsSample], headroom_mb: i64) -> i64 {
    let max_peak = samples
        .iter()
        .filter_map(|s| s.peak_mb.filter(|&mb| mb > 0))
        .max()
        .unwrap_or(0);
    let max_overflow_req = samples
        .iter()
        .filter(|s| s.overflowed && s.requested_mb > 0)
        .map(|s| s.requested_mb)
        .max()
        .unwrap_or(0);
    spawn_core::l0_budget::adaptive_gate_grant_mb(max_peak, max_overflow_req, headroom_mb)
}

pub(super) fn enqueue(store: &PostgresStore, job: &GateJob) -> Result<String, String> {
    let headroom_mb = store
        .active_gate_l0_headroom_mb()
        .unwrap_or(DEFAULT_L0_TMPFS_HEADROOM_MB);
    let tmpfs_mb = match store.recent_gate_tmpfs_samples(&job.repo, ADAPTIVE_TMPFS_SAMPLE_LIMIT) {
        Ok(samples) => adaptive_gate_tmpfs_mb_for(&samples, headroom_mb),
        Err(e) => {
            eprintln!(
                "integrate: adaptive tmpfs lookup failed for {}: {e}; using default {} MiB",
                job.repo, GATE_TMPFS_MB
            );
            GATE_TMPFS_MB
        }
    };
    store
        .remote_job_enqueue(&job.spec_with_tmpfs_mb_and_headroom(tmpfs_mb, headroom_mb))
        .map_err(|e| e.to_string())
}

static FAILOVER_POLICY_SYNCED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FailoverPolicyOverrides {
    pub(super) lost: Option<i64>,
    pub(super) lease_ttl: Option<i64>,
    pub(super) grace: Option<i64>,
}

impl FailoverPolicyOverrides {
    pub(super) fn is_empty(self) -> bool {
        self.lost.is_none() && self.lease_ttl.is_none() && self.grace.is_none()
    }

    pub(super) fn apply_to(self, base: NodeFailoverPolicy) -> (i64, i64, i64) {
        (
            self.lost.unwrap_or(base.lost_ms),
            self.lease_ttl.unwrap_or(base.lease_ttl_ms),
            self.grace.unwrap_or(base.grace_ms),
        )
    }
}

fn parse_policy_bound_ms(
    env_name: &str,
    raw: Option<&str>,
    min_ms: i64,
    max_ms: i64,
    warnings: &mut Vec<String>,
) -> Option<i64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    match text.parse::<i64>().ok().and_then(|s| s.checked_mul(1000)) {
        Some(ms) if (min_ms..=max_ms).contains(&ms) => Some(ms),
        _ => {
            warnings.push(format!(
                "{env_name}: {text:?} is not whole seconds from {} to {}; ignoring override",
                min_ms / 1000,
                max_ms / 1000
            ));
            None
        }
    }
}

pub(super) fn parse_failover_policy_overrides(
    lost: Option<&str>,
    lease_ttl: Option<&str>,
    grace: Option<&str>,
) -> (FailoverPolicyOverrides, Vec<String>) {
    let mut warnings = Vec::new();
    let overrides = FailoverPolicyOverrides {
        lost: parse_policy_bound_ms(
            NODE_V1_LOST_SECS_ENV,
            lost,
            MIN_NODE_LOST_MS,
            MAX_NODE_FAILOVER_MS,
            &mut warnings,
        ),
        lease_ttl: parse_policy_bound_ms(
            NODE_LEASE_TTL_SECS_ENV,
            lease_ttl,
            MIN_NODE_LEASE_TTL_MS,
            MAX_NODE_FAILOVER_MS,
            &mut warnings,
        ),
        grace: parse_policy_bound_ms(
            NODE_LEASE_GRACE_SECS_ENV,
            grace,
            MIN_NODE_GRACE_MS,
            MAX_NODE_FAILOVER_MS,
            &mut warnings,
        ),
    };
    (overrides, warnings)
}

pub(super) fn sync_failover_policy_from_env(store: &PostgresStore) {
    if FAILOVER_POLICY_SYNCED.load(Ordering::Acquire) {
        return;
    }
    let (lost, lease_ttl, grace) = (
        crate::config::env_value(NODE_V1_LOST_SECS_ENV),
        crate::config::env_value(NODE_LEASE_TTL_SECS_ENV),
        crate::config::env_value(NODE_LEASE_GRACE_SECS_ENV),
    );
    let (overrides, warnings) =
        parse_failover_policy_overrides(lost.as_deref(), lease_ttl.as_deref(), grace.as_deref());
    for warning in warnings {
        eprintln!("integrate: {warning}");
    }
    if overrides.is_empty() {
        FAILOVER_POLICY_SYNCED.store(true, Ordering::Release);
        return;
    }
    let current = match store.node_failover_policy() {
        Ok(p) => p,
        Err(e) => return eprintln!("integrate: read failover policy failed: {e}"),
    };
    let (lost_ms, lease_ttl_ms, grace_ms) = overrides.apply_to(current);
    if (lost_ms, lease_ttl_ms, grace_ms)
        != (current.lost_ms, current.lease_ttl_ms, current.grace_ms)
        && let Err(e) = store.set_node_failover_policy(lost_ms, lease_ttl_ms, grace_ms)
    {
        return eprintln!("integrate: sync failover policy failed: {e}");
    }
    FAILOVER_POLICY_SYNCED.store(true, Ordering::Release);
}

pub(super) fn sweep(store: &PostgresStore) -> Result<SweepOutcome, String> {
    let outcome = store.node_sweep().map_err(|e| e.to_string())?;
    if outcome.restart_grace > 0 {
        println!(
            "integrate: nodes swept: {} node(s) in a correlated stale cohort held in the \
             gateway-restart grace window (0 waiting, 0 fenced, 0 lost this pass); nodes that \
             reconnect clear on their next beat, and a cohort still silent past the hard \
             window is lost/fenced on the ordinary timeout",
            outcome.restart_grace
        );
    }
    Ok(outcome)
}

pub(super) fn remove_tree(path: &Path) {
    if std::fs::remove_dir_all(path).is_ok() || !path.exists() {
        return;
    }
    super::chmod_u_rwx(path);
    let _ = std::fs::remove_dir_all(path);
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Waited {
    Queued,
    Leased(i64),
    Completed(Box<RemoteJob>),
    TakenLocal,
    Ended(Option<RemoteJobState>),
}

#[cfg(test)]
pub(super) fn step(
    store: &PostgresStore,
    job_id: &str,
    since: Instant,
    wait: Duration,
) -> Result<Waited, String> {
    let Some(job) = store.remote_job(job_id).map_err(|e| e.to_string())? else {
        return Ok(Waited::Ended(None));
    };
    Ok(match job.state() {
        RemoteJobState::Queued if since.elapsed() < wait => Waited::Queued,
        RemoteJobState::Queued => {
            if store
                .remote_job_take_local(job_id, job.lease_epoch)
                .map_err(|e| e.to_string())?
            {
                Waited::TakenLocal
            } else {
                return step(store, job_id, Instant::now(), wait);
            }
        }
        RemoteJobState::Leased | RemoteJobState::ResultPending => Waited::Leased(job.lease_epoch),
        RemoteJobState::Completed => Waited::Completed(Box::new(job)),
        other => Waited::Ended(Some(other)),
    })
}

#[cfg(test)]
pub(super) fn wait_for_lease(
    store: &PostgresStore,
    job_id: &str,
    wait: Duration,
    every: Duration,
) -> Result<Waited, String> {
    let since = Instant::now();
    loop {
        match step(store, job_id, since, wait)? {
            Waited::Queued => std::thread::sleep(every.min(wait.saturating_sub(since.elapsed()))),
            other => return Ok(other),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Stored {
    pub(super) meta: ResultMeta,
    pub(super) log: Vec<u8>,
}

pub(super) fn read_stored(
    results: &Path,
    job_id: &str,
    lease_epoch: i64,
) -> Result<Stored, String> {
    let dir = results.join(format!("{job_id}.{lease_epoch}"));
    let line = std::fs::read(dir.join("meta.json"))
        .map_err(|e| format!("{}: {e}", dir.join("meta.json").display()))?;
    let meta = stored_meta(&line, job_id, lease_epoch)?;
    let log = std::fs::read(dir.join("log"))
        .map_err(|e| format!("{}: {e}", dir.join("log").display()))?;
    bound_log(meta, log)
}

fn stored_meta(line: &[u8], job_id: &str, lease_epoch: i64) -> Result<ResultMeta, String> {
    let meta = ResultMeta::parse(line.strip_suffix(b"\n").unwrap_or(line))
        .map_err(|e| format!("meta.json: {e:?}"))?;
    if meta.job_id != job_id || i64::try_from(meta.lease_epoch).ok() != Some(lease_epoch) {
        return Err(format!(
            "meta.json is for {} at epoch {}, not {job_id} at {lease_epoch}",
            meta.job_id, meta.lease_epoch
        ));
    }
    Ok(meta)
}

fn bound_log(meta: ResultMeta, log: Vec<u8>) -> Result<Stored, String> {
    meta.check_log(&log).map_err(|e| format!("log: {e:?}"))?;
    Ok(Stored { meta, log })
}

fn exited(code: i64) -> ExitStatus {
    ExitStatus::from_raw(i32::try_from(code & 0xff).unwrap_or(0xff) << 8)
}

pub(super) fn run_of(stored: &Stored) -> Option<gate::Run> {
    let code = stored.meta.exit_code.filter(|c| (0..=255).contains(c))?;
    let (stdout, stderr) = stored.meta.streams(&stored.log).ok()?;
    Some(gate::Run {
        status: exited(code),
        stdout: String::from_utf8_lossy(stdout).into_owned(),
        stderr: String::from_utf8_lossy(stderr).into_owned(),
    })
}

#[derive(Debug)]
pub(super) struct Judged {
    pub(super) evidence: &'static str,
    pub(super) verdict: Option<gate::Verdict>,
    pub(super) failure: Option<GateFailure>,
    pub(super) stated: Option<String>,
    pub(super) strike: bool,
    pub(super) next: Option<FaultNext>,
    pub(super) reason: String,
}

impl Judged {
    fn fault(
        evidence: &'static str,
        strike: bool,
        next: FaultNext,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            evidence,
            verdict: None,
            failure: None,
            stated: None,
            strike,
            next: Some(next),
            reason: reason.into(),
        }
    }

    pub(super) fn unreadable(reason: impl Into<String>) -> Self {
        Self::fault("unreadable_result", false, FaultNext::Keep, reason)
    }

    fn with_failure(mut self, failure: GateFailure) -> Self {
        self.failure = Some(failure);
        self
    }
}

fn parse_verdict_json(verdict: Option<&str>) -> Value {
    verdict
        .and_then(|l| serde_json::from_str(l.trim()).ok())
        .unwrap_or(Value::Null)
}

fn check_inputs(
    meta: &ResultMeta,
    verdict: Option<&str>,
    given: &Value,
) -> (bool, Vec<&'static str>) {
    let line = parse_verdict_json(verdict);
    let commits_differ = ["base", "candidate"]
        .into_iter()
        .any(|f| line[f].as_str() != given[f].as_str() || line[f].as_str().is_none());
    let theirs = meta
        .inputs
        .as_ref()
        .and_then(|i| serde_json::to_value(i).ok())
        .unwrap_or(Value::Null);
    (commits_differ, super::inputs::unequal(&theirs, given))
}

pub(super) fn judge_stored(stored: &Stored, inputs: &Value) -> Judged {
    if let Some(early) = judge_without_a_run(&stored.meta) {
        return early;
    }
    let meta = &stored.meta;
    let verdict = meta.verdict_raw.as_deref();
    let Some(run) = run_of(stored) else {
        let (evidence, reason) = match &meta.signal {
            Some(Signal::Number(n)) => ("signal", format!("the gate died of signal {n}")),
            Some(Signal::Name(n)) => ("signal", format!("the gate died of {n}")),
            None => ("wrapper_error", "the node gave no exit status".to_string()),
        };
        return Judged::fault(evidence, true, FaultNext::Queued, reason);
    };
    let line = parse_verdict_json(verdict);
    if let Some(version) = line.get("v").filter(|v| **v != json!(gate::FACT_VERSION)) {
        let mut judged = Judged::fault(
            "unread_version",
            false,
            FaultNext::FallbackLocal,
            format!("the node's gate wrote a fact of version {version}"),
        );
        judged.failure = gate::decide(&run, verdict).err();
        return judged;
    }
    match gate::decide(&run, verdict) {
        Ok(decided) => {
            let word = if decided.accepted {
                "accepted"
            } else {
                "rejected"
            };
            let (commits_differ, unequal) = check_inputs(meta, verdict, inputs);
            if commits_differ || !unequal.is_empty() {
                let mut judged = Judged::fault(
                    "unequal_inputs",
                    true,
                    FaultNext::Queued,
                    if commits_differ {
                        "the node's verdict names other commits".to_string()
                    } else {
                        format!("the node judged other inputs: {}", unequal.join(", "))
                    },
                );
                judged.stated = Some(word.to_string());
                return judged;
            }
            Judged {
                evidence: word,
                stated: Some(word.to_string()),
                verdict: Some(decided),
                failure: None,
                strike: false,
                next: None,
                reason: "the node's gate gave a verdict".to_string(),
            }
        }
        Err(failure) => {
            let stated = line["verdict"]
                .as_str()
                .filter(|v| matches!(*v, "accepted" | "rejected"))
                .map(str::to_string);
            route_failure(run.status.code(), failure, stated)
        }
    }
}

fn judge_without_a_run(meta: &ResultMeta) -> Option<Judged> {
    if meta.termination == Termination::SelfFenced {
        return Some(Judged {
            evidence: "self_fenced",
            verdict: None,
            failure: None,
            stated: None,
            strike: false,
            next: None,
            reason: "the node fenced itself: the epoch has moved".to_string(),
        });
    }
    if let Some(error) = &meta.wrapper_error {
        let (evidence, strike, reason) = match WrapperErrorKind::classify(error) {
            WrapperErrorKind::TmpfsBudgetExceeded {} => (
                TMPFS_BUDGET_EXCEEDED,
                false,
                "the node's watchdog stopped the job: its RAM tier ran out".to_string(),
            ),
            WrapperErrorKind::ScratchBudgetExceeded {} => (
                SCRATCH_BUDGET_EXCEEDED,
                true,
                "the node's watchdog stopped the job: its data mount ran low".to_string(),
            ),
            WrapperErrorKind::QuotaExhausted {} => (
                QUOTA_EXHAUSTED,
                false,
                "the engine's account is out of quota (quota_exhausted)".to_string(),
            ),
            WrapperErrorKind::RateLimited {} => (
                RATE_LIMITED,
                false,
                "the engine hit a transient rate limit (rate_limited)".to_string(),
            ),
            WrapperErrorKind::AuthFailure {} => (
                AUTH_FAILURE,
                false,
                "the engine failed authentication (auth_failure)".to_string(),
            ),
            WrapperErrorKind::AuthRevoked {} => (
                AUTH_REVOKED,
                false,
                "the engine's authorization was revoked (auth_revoked)".to_string(),
            ),
            _ => (
                "wrapper_error",
                true,
                format!("the gate never started on the node: {error}"),
            ),
        };
        return Some(Judged::fault(evidence, strike, FaultNext::Queued, reason));
    }
    (meta.termination == Termination::TimedOut).then(|| {
        Judged::fault(
            "timed_out",
            true,
            FaultNext::FallbackLocal,
            "the gate ran past its wall clock on the node",
        )
    })
}

fn route_failure(code: Option<i32>, failure: GateFailure, stated: Option<String>) -> Judged {
    let mut judged = match (&failure, code) {
        (GateFailure::NoRoom { short, .. }, _) => {
            let slot = matches!(short, Shortfall::Slot { .. });
            Judged::fault(
                if slot { "no_room_slot" } else { "no_room" },
                !slot,
                FaultNext::Queued,
                format!("no room on the node: {}", short.line()),
            )
        }
        (GateFailure::BaseDisagrees { scenario, .. }, _) => Judged::fault(
            "base_disagrees",
            true,
            FaultNext::Queued,
            format!("the base disagreed with itself on the node ({scenario})"),
        ),
        (GateFailure::HostFault { on, scenario, .. }, _) => Judged::fault(
            "host_fault",
            true,
            if on == "sandbox" || on == "test server" || on == "base" {
                FaultNext::Queued
            } else {
                FaultNext::FallbackLocal
            },
            format!("a host fault on the node, on {on} ({scenario})"),
        ),
        (GateFailure::MemoryLimit { scope, .. }, _) => Judged::fault(
            "host_fault",
            true,
            FaultNext::Queued,
            format!("the gate was killed by its memory limit on the node ({scope})"),
        ),
        (GateFailure::ValidatorDefect { scenario, .. }, _) => Judged::fault(
            "validator_defect",
            true,
            FaultNext::FallbackLocal,
            format!("a host fault on the node, on candidate and base ({scenario})"),
        ),
        (GateFailure::MainRed { scenario, .. }, _) => Judged::fault(
            "main_red",
            false,
            FaultNext::FallbackLocal,
            format!("main is red on {scenario} on the node"),
        ),
        (GateFailure::CannotJudge { scenario, .. }, _) if scenario == "dependencies" => {
            Judged::fault(
                "cannot_judge",
                true,
                FaultNext::Queued,
                format!("the node cannot judge {scenario}"),
            )
        }
        (GateFailure::CannotJudge { scenario, .. }, _) => Judged::fault(
            "cannot_judge",
            false,
            FaultNext::FallbackLocal,
            format!("the node cannot judge {scenario}"),
        ),
        (_, Some(3)) => Judged::fault(
            "aborted",
            true,
            FaultNext::Queued,
            "the node's gate refused its setup (exit 3)",
        ),
        (_, Some(gate::NO_ROOM_EXIT | gate::HOST_FAULT_EXIT)) => Judged::fault(
            "aborted",
            true,
            FaultNext::Queued,
            format!("the node's gate exited {} with no fact", code.unwrap_or(-1)),
        ),
        (_, Some(code)) if code >= 128 => Judged::fault(
            "signal",
            true,
            FaultNext::Queued,
            format!("the node's gate ended with {code} (signal {})", code - 128),
        ),
        _ => Judged::fault(
            "aborted",
            true,
            FaultNext::Queued,
            match &failure {
                GateFailure::Aborted { reason, .. } => format!("the node's gate: {reason}"),
                other => format!("the node's gate: {other:?}"),
            },
        ),
    };
    judged.stated = stated;
    judged.with_failure(failure)
}

pub(super) fn next_for(kind: RemoteJobKind, next: FaultNext) -> FaultNext {
    match (kind, next) {
        (RemoteJobKind::GateShadow, FaultNext::FallbackLocal | FaultNext::DeadLetter) => {
            FaultNext::Keep
        }
        _ => next,
    }
}

pub(super) fn settle(
    store: &PostgresStore,
    job: &RemoteJob,
    judged: &Judged,
) -> Result<Settlement, String> {
    let Some(next) = judged.next else {
        if judged.verdict.is_none() {
            return Ok(Settlement::Nothing);
        }
        return store
            .remote_job_valid(&job.job_id, job.lease_epoch)
            .map(|applied| Settlement::Valid { applied })
            .map_err(|e| format!("its valid run not judged: {e}"));
    };
    store
        .remote_job_fault(
            &job.job_id,
            job.lease_epoch,
            judged.evidence,
            judged.strike,
            next_for(job.kind, next),
        )
        .map(Settlement::Fault)
        .map_err(|e| format!("its fault not judged: {e}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Settlement {
    Nothing,
    Valid { applied: bool },
    Fault(FaultOutcome),
}

impl Settlement {
    #[cfg(test)]
    pub(super) fn fault(self) -> Option<FaultOutcome> {
        match self {
            Self::Fault(o) => Some(o),
            Self::Nothing | Self::Valid { .. } => None,
        }
    }

    pub(super) fn closes_epoch(self) -> bool {
        match self {
            Self::Valid { applied } => applied,
            Self::Fault(FaultOutcome::Applied { next, .. }) => next != FaultNext::Keep,
            Self::Fault(FaultOutcome::NotApplied) | Self::Nothing => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fallback {
    FallbackLocal,
    RemoteRequired,
}

impl Fallback {
    pub(super) fn apply(self, outcome: PrimaryOutcome) -> PrimaryOutcome {
        match (self, outcome) {
            (Self::RemoteRequired, PrimaryOutcome::Local { why, log }) => {
                PrimaryOutcome::Refused { why, log }
            }
            (_, outcome) => outcome,
        }
    }
}

pub(super) fn redacted_log_tail(raw: &[u8]) -> String {
    const SCAN_LIMIT: usize = REMOTE_LOG_TAIL_BYTES * 2;
    if raw.is_empty() {
        return String::new();
    }
    let mut start = raw.len().saturating_sub(SCAN_LIMIT);
    while start < raw.len() && (raw[start] & 0b1100_0000) == 0b1000_0000 {
        start += 1;
    }
    let text = String::from_utf8_lossy(&raw[start..]);
    let redacted = spawn_core::redact::redact(&text);
    super::retained::tail(&redacted, REMOTE_LOG_TAIL_BYTES).to_string()
}

pub(super) fn remote_required_with_log(why: &str, log: String) -> GateFailure {
    GateFailure::Aborted {
        reason: format!("{REMOTE_REQUIRED}: {why}"),
        log,
    }
}

pub(super) fn remote_required(why: &str) -> GateFailure {
    remote_required_with_log(why, String::new())
}

#[derive(Clone)]
pub(super) enum Route {
    Here,
    Nodes(Arc<Primary>),
    Refused(String),
}

impl Route {
    pub(super) fn judges_here(&self) -> bool {
        match self {
            Self::Here => true,
            Self::Nodes(p) => p.settings.fallback == Fallback::FallbackLocal,
            Self::Refused(_) => false,
        }
    }

    pub(super) fn refusal(&self, what: &str) -> Option<GateFailure> {
        match self {
            Self::Here => None,
            Self::Nodes(p) => (p.settings.fallback == Fallback::RemoteRequired)
                .then(|| remote_required(&format!("{what} is queued for no node"))),
            Self::Refused(why) => Some(remote_required(why)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrimarySettings {
    pub(super) fallback: Fallback,
    pub(super) believe_reject: bool,
    pub(super) spool: Spool,
    pub(super) cargo_home: PathBuf,
    pub(super) queue_wait: Duration,
    pub(super) every: Duration,
    pub(super) limit: Duration,
}

pub(super) fn gate_remote(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<Fallback>, String> {
    match lookup(GATE_REMOTE_ENV).as_deref().map(str::trim) {
        None | Some("" | "local") => Ok(None),
        Some("node") => Ok(Some(Fallback::FallbackLocal)),
        Some("node-required") => Ok(Some(Fallback::RemoteRequired)),
        Some(other) => Err(format!(
            "{GATE_REMOTE_ENV} is local, node or node-required, not {other:?}"
        )),
    }
}

pub(super) fn primary_settings(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<PrimarySettings>, String> {
    let Some(fallback) = gate_remote(&lookup)? else {
        return Ok(None);
    };
    let believe_reject = match (
        fallback,
        lookup(BELIEVE_REJECT_ENV).as_deref().map(str::trim),
    ) {
        (Fallback::FallbackLocal, None | Some("" | "0")) => false,
        (_, Some("1")) | (Fallback::RemoteRequired, None | Some("")) => true,
        (Fallback::FallbackLocal, Some(other)) => {
            return Err(format!("{BELIEVE_REJECT_ENV} is 1 or 0, not {other:?}"));
        }
        (Fallback::RemoteRequired, Some(other)) => {
            return Err(format!(
                "{GATE_REMOTE_ENV}=node-required believes a node's rejection: {BELIEVE_REJECT_ENV} \
                 is 1 or unset, not {other:?}"
            ));
        }
    };
    let spool = spool_from(&lookup)?;
    let cargo_home = lookup("CARGO_HOME")
        .filter(|t| !t.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| lookup("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .ok_or_else(|| format!("{GATE_REMOTE_ENV}=node(-required) needs CARGO_HOME or HOME"))?;
    Ok(Some(PrimarySettings {
        fallback,
        believe_reject,
        spool,
        cargo_home,
        queue_wait: queue_wait_or(
            lookup(QUEUE_WAIT_ENV).as_deref(),
            match fallback {
                Fallback::FallbackLocal => DEFAULT_QUEUE_WAIT,
                Fallback::RemoteRequired => REQUIRED_QUEUE_WAIT,
            },
        ),
        every: PRIMARY_EVERY,
        limit: Duration::from_secs(GATE_TIMEOUT_S) + PRIMARY_GRACE,
    }))
}

pub(super) fn spool_from(lookup: &impl Fn(&str) -> Option<String>) -> Result<Spool, String> {
    let set = |name: &str| lookup(name).filter(|t| !t.trim().is_empty());
    let shared = set(ARTIFACTS_ENV).is_some() || set(RESULTS_ENV).is_some();
    match (set(ADMIN_URL_ENV), set(ADMIN_TOKEN_FILE_ENV)) {
        (None, None) => {
            let dir = |name: &str| -> Result<PathBuf, String> {
                lookup(name)
                    .map(|t| PathBuf::from(t.trim()))
                    .filter(|p| p.is_absolute())
                    .ok_or_else(|| {
                        format!(
                            "{GATE_REMOTE_ENV}=node(-required) needs {name}, an absolute \
                             directory (or {ADMIN_URL_ENV} with {ADMIN_TOKEN_FILE_ENV})"
                        )
                    })
            };
            Ok(Spool::Shared {
                artifacts: dir(ARTIFACTS_ENV)?,
                results: dir(RESULTS_ENV)?,
            })
        }
        _ if shared => Err(format!(
            "{GATE_REMOTE_ENV}=node(-required) reaches the gateway's files through \
             {ARTIFACTS_ENV} and {RESULTS_ENV} (a directory shared with it) or through \
             {ADMIN_URL_ENV} and {ADMIN_TOKEN_FILE_ENV} (its loopback admin bridge), not both"
        )),
        (Some(url), Some(token_file)) => {
            let token_file = PathBuf::from(token_file.trim());
            if !token_file.is_absolute() {
                return Err(format!("{ADMIN_TOKEN_FILE_ENV} must be an absolute path"));
            }
            AdminBridge::new(&url, &token_file).map(Spool::Bridge)
        }
        _ => Err(format!(
            "{ADMIN_URL_ENV} and {ADMIN_TOKEN_FILE_ENV} go together: set both or neither"
        )),
    }
}

pub(crate) fn publish_context_pack(
    root: &Path,
    archive: &[u8],
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<ArtifactUrl, String> {
    let artifacts = match spool_from(lookup)? {
        Spool::Shared { artifacts, .. } => Artifacts::new(artifacts),
        Spool::Bridge(bridge) => Artifacts::bridged(root.join(".remote-agent"), bridge),
    };
    Ok(artifacts
        .put_bytes(archive, &|| false)?
        .url(ArtifactRole::ContextPack))
}

pub(super) fn repo_slug(mirror: &Path) -> String {
    mirror
        .file_name()
        .map(|n| n.to_string_lossy().trim_end_matches(".git").to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "repo".to_string())
}

pub(super) struct PrimaryRequest<'a> {
    pub(super) task: Option<i64>,
    pub(super) whose: String,
    pub(super) priority: Option<i32>,
    pub(super) prefix: &'static str,
    pub(super) judging_id: Option<String>,
    pub(super) repo: &'a Path,
    pub(super) base: &'a str,
    pub(super) candidate: &'a str,
    pub(super) scenarios: &'a Path,
    pub(super) scenario: Option<&'a Path>,
    pub(super) gate_env: &'a [(String, String)],
    pub(super) test_database: bool,
    pub(super) required_labels: &'a [String],
    pub(super) d6_border: Option<(Arc<CasMerkleStore>, DynRefLedger)>,
}

pub(super) struct HeadRequest<'a> {
    pub(super) mirror: &'a Path,
    pub(super) base: &'a str,
    pub(super) head: &'a str,
    pub(super) scenarios: &'a Path,
    pub(super) scenario: Option<&'a Path>,
    pub(super) gate_env: &'a [(String, String)],
    pub(super) test_database: bool,
    pub(super) required_labels: &'a [String],
}

#[derive(Debug)]
pub(super) enum PrimaryOutcome {
    Believed(Box<Believed>),
    Local { why: String, log: String },
    Stopped,
    Refused { why: String, log: String },
    Unjudged(Box<Unjudged>),
}

#[derive(Debug)]
pub(super) struct Unjudged {
    pub(super) given: Value,
    pub(super) env: Value,
    pub(super) why: String,
    pub(super) failure: Option<GateFailure>,
    pub(super) base_check: Option<String>,
    pub(super) log: String,
}

#[derive(Debug)]
pub(super) struct Believed {
    pub(super) job_id: String,
    pub(super) verdict: gate::Verdict,
    pub(super) given: Value,
    pub(super) env: Value,
    pub(super) belief: &'static str,
    pub(super) base_check: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Look {
    Queued,
    Leased(i64),
    Raced,
    TakenLocal,
    Completed,
    Ended(RemoteJobState),
}

pub(super) fn look(
    store: &PostgresStore,
    row: &RemoteJob,
    since: Instant,
    wait: Duration,
) -> Result<Look, String> {
    Ok(match row.state() {
        RemoteJobState::Queued if since.elapsed() < wait => Look::Queued,
        RemoteJobState::Queued => {
            if store
                .remote_job_take_local(&row.job_id, row.lease_epoch)
                .map_err(|e| e.to_string())?
            {
                Look::TakenLocal
            } else {
                Look::Raced
            }
        }
        RemoteJobState::Leased | RemoteJobState::ResultPending => Look::Leased(row.lease_epoch),
        RemoteJobState::Completed => Look::Completed,
        other => Look::Ended(other),
    })
}

pub(super) fn node_name_of(store: &PostgresStore, row: &RemoteJob, stored: &Stored) -> String {
    let id = row.node_id().unwrap_or_default().to_string();
    store
        .nodes_v1()
        .ok()
        .and_then(|nodes| {
            nodes
                .into_iter()
                .find(|n| n.node_id.as_deref() == Some(id.as_str()))
        })
        .map(|n| n.name)
        .or_else(|| {
            stored
                .meta
                .env
                .as_ref()
                .and_then(|e| e.get("node").cloned())
        })
        .unwrap_or_else(|| id.chars().take(12).collect())
}

fn node_env(stored: &Stored, node: &str) -> Value {
    let meta = &stored.meta;
    let said = |name: &str| meta.env.as_ref().and_then(|e| e.get(name).cloned());
    let toolchain = said("toolchain").or_else(|| {
        meta.streams(&stored.log)
            .ok()
            .and_then(|(out, _)| super::inputs::toolchain_of(&String::from_utf8_lossy(out)))
    });
    json!({"host": said("host"), "toolchain": toolchain, "runner": format!("node:{node}")})
}

fn inputs_verified(meta: &ResultMeta, given: &Value) -> bool {
    let (commits_differ, unequal) = check_inputs(meta, meta.verdict_raw.as_deref(), given);
    !commits_differ && unequal.is_empty()
}

fn of_the_base(failure: &GateFailure) -> bool {
    matches!(
        failure,
        GateFailure::MainRed { .. } | GateFailure::ValidatorDefect { .. }
    ) || matches!(
        failure,
        GateFailure::HostFault { on, .. } if on == "base" || on == "candidate and base"
    )
}

#[derive(Debug)]
pub(super) enum Settled {
    Believed(PrimaryOutcome),
    Requeued { why: String, log: String },
    Local { why: String, log: String },
    Stopped,
}

pub(super) fn belief(judged: &Judged, believe_reject: bool) -> Option<&'static str> {
    let verdict = judged.verdict.as_ref()?;
    if verdict.accepted {
        Some("M3a")
    } else if believe_reject {
        Some("M3b")
    } else {
        None
    }
}

pub(super) fn names_no_work_failure(verdict: &gate::Verdict, test_database: bool) -> bool {
    !verdict.accepted
        && test_database
        && super::host::host_fault(&verdict.reason, &verdict.output, || {
            vec!["the node's test server (not this host's log)".to_string()]
        })
        .is_some()
}

pub(super) struct Primary {
    pub(super) settings: PrimarySettings,
    artifacts: Artifacts,
    work: PathBuf,
    registry: std::sync::Mutex<Option<(Option<String>, Instant, RegistryManifest)>>,
    pack_cache: std::sync::Mutex<Option<PackCache>>,
}

fn cargo_lock_sha256(controller: &Path) -> Option<String> {
    if !controller.join("Cargo.toml").is_file() {
        return None;
    }
    let lock = controller.join("Cargo.lock");
    lock.is_file()
        .then(|| hash_file(&lock).ok().map(|(d, _)| d))
        .flatten()
}

fn ensure_cargo_registry_fresh(
    controller: &Path,
    cargo_home: &Path,
    stopped: Stopped<'_>,
) -> Result<(), String> {
    let manifest = controller.join("Cargo.toml");
    let offline = Command::new("cargo")
        .args(["fetch", "--locked", "--offline", "--manifest-path"])
        .arg(&manifest)
        .env("CARGO_HOME", cargo_home)
        .stdin(Stdio::null())
        .output();
    match offline {
        Ok(out) if out.status.success() => return Ok(()),
        Err(_) => return Ok(()),
        Ok(_) => {}
    }
    if stopped() {
        return Err(STOPPED.to_string());
    }
    match Command::new("cargo")
        .args(["fetch", "--locked", "--manifest-path"])
        .arg(&manifest)
        .env("CARGO_HOME", cargo_home)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => {
            eprintln!(
                "integrate: refreshed cargo registry {} for updated Cargo.lock",
                cargo_home.display()
            );
        }
        Ok(out) => {
            let err = bounded_diagnostic(&String::from_utf8_lossy(&out.stderr), 200);
            eprintln!(
                "integrate: cargo fetch --locked for {} failed (using existing cache): {err}",
                cargo_home.display()
            );
        }
        Err(e) => {
            eprintln!(
                "integrate: cargo fetch --locked for {} could not start (using existing cache): {e}",
                cargo_home.display()
            );
        }
    }
    Ok(())
}

/// The last controller pack, keyed by a metadata fingerprint so repeated gates skip the
/// scenarios copy, the multi-MiB gate-binary reads and the pack key hash.
struct PackCache {
    fingerprint: String,
    scenarios_sha256: String,
    pack: ControllerPack,
}

fn bounded_diagnostic(text: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "...";
    let sanitized = text.replace(['\r', '\n'], " ");
    if sanitized.len() <= max_bytes {
        return sanitized;
    }
    if max_bytes <= ELLIPSIS.len() {
        return sanitized[..sanitized.floor_char_boundary(max_bytes)].to_owned();
    }
    let end = sanitized.floor_char_boundary(max_bytes - ELLIPSIS.len());
    format!("{}{ELLIPSIS}", &sanitized[..end])
}

fn d6_snapshot_id(ledger: &dyn RefLedger, commit_hex: &str) -> Result<Option<Digest>, String> {
    let displayed = bounded_diagnostic(&format!("{commit_hex:?}"), 64);
    let oid = GitOid::parse_hex(commit_hex).map_err(|_| format!("invalid commit {displayed}"))?;
    ledger
        .get_snapshot_by_oid(&oid)
        .map(|s| s.map(|snap| snap.id))
        .map_err(|e| {
            format!(
                "ledger lookup {commit_hex}: {}",
                bounded_diagnostic(&e.to_string(), 256)
            )
        })
}

enum MirrorBaseline {
    Cached(Published),
    File(PathBuf),
}

struct FollowCtx<'a> {
    store: &'a PostgresStore,
    whose: &'a str,
    given: &'a Value,
    test_database: bool,
    stopped: Stopped<'a>,
}

impl Primary {
    pub(super) fn new(settings: PrimarySettings, work: PathBuf) -> Self {
        let artifacts = match &settings.spool {
            Spool::Shared { artifacts, .. } => Artifacts::new(artifacts.clone()),
            Spool::Bridge(bridge) => Artifacts::bridged(work.join(".artifacts"), bridge.clone()),
        };
        Self {
            settings,
            artifacts,
            work,
            registry: std::sync::Mutex::new(None),
            pack_cache: std::sync::Mutex::new(None),
        }
    }

    fn registry(
        &self,
        controller: &Path,
        stopped: Stopped<'_>,
    ) -> Result<RegistryManifest, String> {
        let lock_sha = cargo_lock_sha256(controller);
        let mut cached = lock_unpoison(&self.registry);
        if let Some((cached_lock, read, manifest)) = cached.as_ref()
            && *cached_lock == lock_sha
            && read.elapsed() < PRIMARY_REGISTRY_EVERY
        {
            return Ok(manifest.clone());
        }
        if lock_sha.is_some() {
            ensure_cargo_registry_fresh(controller, &self.settings.cargo_home, stopped)?;
        }
        let manifest = self
            .artifacts
            .registry_manifest(&self.settings.cargo_home, stopped)?;
        *cached = Some((lock_sha, Instant::now(), manifest.clone()));
        Ok(manifest)
    }

    fn requires_of(
        &self,
        controller: &Path,
        registry: String,
        gate_requires: Option<BTreeMap<String, String>>,
        stopped: Stopped<'_>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut requires = BTreeMap::from([
            ("registry".to_string(), registry),
            ("pg".to_string(), PG_MAJOR.to_string()),
        ]);
        if let Some((_, mut lock)) = open_web_lock(controller)? {
            let published = self.artifacts.put_open_copy(&mut lock, stopped)?;
            requires.insert("web_lock".to_string(), published.digest.hex().to_string());
        }
        if let Some(channel) = toolchain_channel(controller)? {
            requires.insert("toolchain".to_string(), channel);
        }
        if let Some(gate_requires) = gate_requires {
            requires.extend(gate_requires);
        }
        Ok(requires)
    }

    fn publish_bundles(
        &self,
        request: &PrimaryRequest<'_>,
        stopped: Stopped<'_>,
    ) -> Result<(Option<Published>, Published), String> {
        let needs_delta = request.base != request.candidate;
        if let Some((cas, ledger)) = &request.d6_border {
            return self.publish_d6_bundles(
                request,
                &D6Export {
                    cas,
                    ledger: ledger.as_ref(),
                    mirror: Some(request.repo),
                },
                needs_delta,
                stopped,
            );
        }
        let delta = needs_delta
            .then(|| {
                self.artifacts
                    .delta_bundle(request.repo, request.base, request.candidate, stopped)
            })
            .transpose()?;
        let baseline = self
            .artifacts
            .baseline_bundle(request.repo, request.base, stopped)?;
        Ok((delta, baseline))
    }

    fn publish_d6_bundles(
        &self,
        request: &PrimaryRequest<'_>,
        d6: &D6Export<'_>,
        needs_delta: bool,
        stopped: Stopped<'_>,
    ) -> Result<(Option<Published>, Published), String> {
        let base_snap = d6_snapshot_id(d6.ledger, request.base)?;
        let candidate_snap = if needs_delta {
            d6_snapshot_id(d6.ledger, request.candidate)?
        } else {
            base_snap.clone()
        };
        let (mirror_delta, mirror_baseline) = (
            needs_delta && (base_snap.is_none() || candidate_snap.is_none()),
            base_snap.is_none(),
        );
        let (delta_file, baseline_source) = if mirror_delta || mirror_baseline {
            self.prepare_mirror_fallback_bundles(
                request,
                base_snap.is_some(),
                (mirror_delta, mirror_baseline),
                stopped,
            )?
        } else {
            (None, None)
        };
        let delta = if let Some(df) = delta_file {
            match self.artifacts.put_file(&df, stopped) {
                Ok(p) => Some(p),
                Err(e) => {
                    if let Some(MirrorBaseline::File(bf)) = &baseline_source {
                        let _ = std::fs::remove_file(bf);
                    }
                    return Err(e);
                }
            }
        } else if needs_delta {
            Some(self.artifacts.export_d6_bundle(
                d6,
                &[
                    BorderRefTarget {
                        git_ref: "refs/gate/base".to_string(),
                        snapshot: base_snap.as_ref().expect("checked Some").clone(),
                    },
                    BorderRefTarget {
                        git_ref: "refs/gate/candidate".to_string(),
                        snapshot: candidate_snap.expect("checked Some"),
                    },
                ],
                &["refs/gate/candidate", &format!("^{}", request.base)],
                stopped,
            )?)
        } else {
            None
        };
        let baseline = match baseline_source {
            Some(MirrorBaseline::Cached(p)) => p,
            Some(MirrorBaseline::File(bf)) => {
                let p = self.artifacts.put_file(&bf, stopped)?;
                self.artifacts.remember("baseline", request.base, &p);
                p
            }
            None => {
                if let Some(p) = self.artifacts.cached("baseline", request.base, stopped)? {
                    p
                } else {
                    let p = self.artifacts.export_d6_bundle(
                        d6,
                        &[BorderRefTarget {
                            git_ref: "refs/gate/base".to_string(),
                            snapshot: base_snap.expect("checked Some"),
                        }],
                        &["refs/gate/base"],
                        stopped,
                    )?;
                    self.artifacts.remember("baseline", request.base, &p);
                    p
                }
            }
        };
        Ok((delta, baseline))
    }

    fn prepare_mirror_fallback_bundles(
        &self,
        request: &PrimaryRequest<'_>,
        base_in_d6: bool,
        (mirror_delta, mirror_baseline): (bool, bool),
        stopped: Stopped<'_>,
    ) -> Result<(Option<PathBuf>, Option<MirrorBaseline>), String> {
        let missing_delta = if base_in_d6 {
            request.candidate
        } else {
            request.base
        };
        let first_missing = if mirror_delta {
            missing_delta
        } else {
            request.base
        };
        let baseline_cache_hit = if mirror_baseline {
            self.artifacts.cached("baseline", request.base, stopped)?
        } else {
            None
        };
        let needs_hold = mirror_delta || (mirror_baseline && baseline_cache_hit.is_none());
        let _hold = needs_hold
            .then(|| {
                crate::sources::hold_safe_mirror(request.repo).map_err(|e| {
                    if std::fs::symlink_metadata(request.repo).is_err() {
                        format!("commit {first_missing} missing from D6 RefLedger")
                    } else {
                        format!(
                            "commit {first_missing} missing from D6 RefLedger (unsafe bare mirror: {})",
                            bounded_diagnostic(&e.to_string(), 256)
                        )
                    }
                })
            })
            .transpose()?;
        let repo_str = request.repo.to_string_lossy();
        if mirror_delta
            && !(super::git_has_commit(&repo_str, request.base)
                && super::git_has_commit(&repo_str, request.candidate))
        {
            return Err(format!("commit {missing_delta} missing from D6 RefLedger"));
        }
        if mirror_baseline
            && baseline_cache_hit.is_none()
            && !super::git_has_commit(&repo_str, request.base)
        {
            return Err(format!("commit {} missing from D6 RefLedger", request.base));
        }
        eprintln!(
            "remote gate: commit {} missing from D6 RefLedger, falling back to bare mirror",
            super::short_commit(first_missing)
        );
        let delta_file = mirror_delta
            .then(|| {
                self.artifacts.make_bundle_held(
                    request.repo,
                    &[("refs/gate/candidate", request.candidate)],
                    &["refs/gate/candidate", &format!("^{}", request.base)],
                )
            })
            .transpose()?;
        let baseline_source = if mirror_baseline {
            if let Some(p) = baseline_cache_hit {
                Some(MirrorBaseline::Cached(p))
            } else {
                match self.artifacts.make_bundle_held(
                    request.repo,
                    &[("refs/gate/base", request.base)],
                    &["refs/gate/base"],
                ) {
                    Ok(f) => Some(MirrorBaseline::File(f)),
                    Err(e) => {
                        if let Some(df) = &delta_file {
                            let _ = std::fs::remove_file(df);
                        }
                        return Err(e);
                    }
                }
            }
        } else {
            None
        };
        Ok((delta_file, baseline_source))
    }

    /// The controller pack and its scenarios digest, served from the metadata cache when the
    /// inputs are unchanged so no scenarios copy, gate-binary read, or key hash is repeated.
    fn gate_pack(
        &self,
        request: &PrimaryRequest<'_>,
        controller: &Path,
        scenarios_at: &Path,
        controller_commit: &str,
        stopped: Stopped<'_>,
    ) -> Result<(ControllerPack, String), String> {
        let scenarios = request.scenarios;
        let fingerprint = pack_fingerprint(controller, scenarios, controller_commit)?;
        if let Some(cache) = lock_unpoison(&self.pack_cache).as_ref()
            && cache.fingerprint == fingerprint
        {
            return Ok((cache.pack.clone(), cache.scenarios_sha256.clone()));
        }
        std::fs::create_dir_all(&self.work).ctx(self.work.display())?;
        let snapshot = self.work.join(unique(
            &request
                .task
                .map_or_else(|| request.prefix.to_string(), |t| format!("task-{t}")),
        ));
        let snap_guard = Discard::dir(&snapshot);
        super::copy_tree(scenarios, &snapshot)
            .ctx(format_args!("cannot copy {}", scenarios.display()))?;
        let sha = super::inputs::scenarios_sha256(&snapshot)
            .ok_or_else(|| format!("{} cannot be read whole", scenarios.display()))?;
        let pack = self.artifacts.controller_pack_publish(
            controller,
            &snapshot,
            scenarios_at,
            controller_commit,
            &sha,
            stopped,
        )?;
        drop(snap_guard);
        *lock_unpoison(&self.pack_cache) = Some(PackCache {
            fingerprint,
            scenarios_sha256: sha.clone(),
            pack: pack.clone(),
        });
        Ok((pack, sha))
    }

    pub(super) fn publish(
        &self,
        request: &PrimaryRequest<'_>,
        stopped: Stopped<'_>,
    ) -> Result<GateJob, String> {
        let scenarios = request.scenarios;
        let controller = super::inputs::controller_of(scenarios)
            .ok_or_else(|| format!("{} has no controller above it", scenarios.display()))?;
        let controller_commit = super::inputs::controller_commit(&controller).ok_or_else(|| {
            format!(
                "{} names no controller commit: a node could not say what it judged",
                controller.join(".controller").display()
            )
        })?;
        let scenarios_at = scenarios
            .strip_prefix(&controller)
            .map_err(|_| format!("{} is not inside its controller", scenarios.display()))?
            .to_path_buf();
        let registry = self.registry(&controller, stopped)?;
        let (pack, scenarios_sha256) = self.gate_pack(
            request,
            &controller,
            &scenarios_at,
            &controller_commit,
            stopped,
        )?;
        let (delta, baseline) = self.publish_bundles(request, stopped)?;
        let inputs = json!({
            "base": request.base,
            "candidate": request.candidate,
            "controller": controller_commit,
            "scenarios_sha256": scenarios_sha256,
            "scenario": request.scenario.and_then(Path::file_name).map(|n| n.to_string_lossy().to_string()),
        });
        let requires = self.requires_of(
            &controller,
            registry.registry,
            pack.gate_requires.clone(),
            stopped,
        )?;
        let forward_new_env = new_node_gate_env_enabled(crate::config::env_value);
        let grant_env = grant_env_compat(request.gate_env, forward_new_env);
        if !forward_new_env
            && request
                .gate_env
                .iter()
                .any(|(n, _)| NEW_NODE_ONLY_GATE_ENV.contains(&n.as_str()))
        {
            eprintln!(
                "integrate: remote gate {} withholds new-node-only gate env \
                 ({}) for compatibility with spawn-node v0.1.11 and earlier; set \
                 {NEW_NODE_GATE_ENV_SWITCH}=1 after the node allowlist rollout to forward it",
                request.prefix,
                NEW_NODE_ONLY_GATE_ENV.join(", ")
            );
        }
        Ok(GateJob {
            kind: RemoteJobKind::Gate,
            job_id: job_id(request.prefix, request.candidate),
            judging_id: request.judging_id.clone(),
            task_id: request.task,
            priority: request.priority,
            repo: repo_slug(request.repo),
            inputs,
            env: grant_env,
            artifacts: delta
                .map(|d| d.url(ArtifactRole::DeltaBundle))
                .into_iter()
                .chain([
                    baseline.url(ArtifactRole::BaselineBundle),
                    pack.published.url(ArtifactRole::ControllerPack),
                ])
                .collect(),
            requires,
            required_labels: request.required_labels.to_vec(),
        })
    }

    pub(super) fn judge(
        &self,
        store: &PostgresStore,
        request: &PrimaryRequest<'_>,
        stopped: &dyn Fn() -> bool,
    ) -> PrimaryOutcome {
        let outcome = if stopped() {
            PrimaryOutcome::Stopped
        } else {
            match self.publish(request, stopped) {
                _ if stopped() => PrimaryOutcome::Stopped,
                Err(e) => PrimaryOutcome::Local {
                    why: format!("not queued for a node: {e}"),
                    log: String::new(),
                },
                Ok(job) => match enqueue(store, &job) {
                    Err(e) => PrimaryOutcome::Local {
                        why: format!("not queued for a node: {e}"),
                        log: String::new(),
                    },
                    Ok(job_id) => {
                        println!(
                            "integrate: {}: its gate queued for a node as {job_id} (a lease within {} s)",
                            request.whose,
                            self.settings.queue_wait.as_secs()
                        );
                        self.follow(
                            store,
                            &request.whose,
                            &job_id,
                            &job.inputs,
                            request.test_database,
                            stopped,
                        )
                    }
                },
            }
        };
        self.settings.fallback.apply(outcome)
    }

    fn with_last_fault(base_why: String, last_fault: Option<(String, String)>) -> PrimaryOutcome {
        match last_fault {
            Some((prev_why, prev_log)) => PrimaryOutcome::Local {
                why: format!("{base_why}; last fault: {prev_why}"),
                log: prev_log,
            },
            None => PrimaryOutcome::Local {
                why: base_why,
                log: String::new(),
            },
        }
    }

    pub(super) fn follow(
        &self,
        store: &PostgresStore,
        whose: &str,
        job_id: &str,
        given: &Value,
        test_database: bool,
        stopped: &dyn Fn() -> bool,
    ) -> PrimaryOutcome {
        let ctx = FollowCtx {
            store,
            whose,
            given,
            test_database,
            stopped,
        };
        let (queue_wait, limit) = (self.settings.queue_wait, self.settings.limit);
        let mut since = Instant::now();
        let mut deadline = since + queue_wait + limit;
        let mut leased: Option<i64> = None;
        let mut failures = 0u32;
        let mut last_fault: Option<(String, String)> = None;
        loop {
            if stopped() {
                Self::abandon(store, job_id);
                return PrimaryOutcome::Stopped;
            }
            if Instant::now() >= deadline {
                Self::abandon(store, job_id);
                return Self::with_last_fault(
                    format!("no node's result for {job_id} within {} s", limit.as_secs()),
                    last_fault,
                );
            }
            let looked = store.remote_job(job_id).se().and_then(|opt| {
                opt.map(|row| look(store, &row, since, queue_wait).map(|l| (l, row)))
                    .transpose()
            });
            let (looked, row) = match looked {
                Ok(Some(v)) => {
                    failures = 0;
                    v
                }
                Ok(None) => {
                    return Self::with_last_fault(
                        format!("{job_id} is gone from the ledger"),
                        last_fault,
                    );
                }
                Err(e) => {
                    failures += 1;
                    eprintln!("integrate: {whose}'s node gate {job_id}: {e}");
                    if failures >= PRIMARY_READ_FAILURES {
                        Self::abandon(store, job_id);
                        return Self::with_last_fault(
                            format!("the ledger cannot be read: {e}"),
                            last_fault,
                        );
                    }
                    std::thread::sleep(self.settings.every);
                    continue;
                }
            };
            match looked {
                Look::Queued => std::thread::sleep(self.settings.every),
                Look::Leased(epoch) => {
                    since = Instant::now();
                    if leased != Some(epoch) {
                        leased = Some(epoch);
                        deadline = since + limit;
                    }
                    std::thread::sleep(self.settings.every);
                }
                Look::Raced => {
                    println!(
                        "integrate: {whose}'s node gate {job_id}: a node leased it as it \
                         was taken back; its result is waited for"
                    );
                    since = Instant::now();
                }
                Look::TakenLocal => {
                    return Self::with_last_fault(
                        format!(
                            "no node leased {job_id} within {} s: taken back (fallback_local)",
                            queue_wait.as_secs()
                        ),
                        last_fault,
                    );
                }
                Look::Completed => match self.completed(&ctx, &row, deadline) {
                    Settled::Believed(outcome) => return outcome,
                    Settled::Requeued { why, log } => {
                        last_fault = Some((why, log));
                        since = Instant::now();
                        deadline = since + queue_wait + limit;
                    }
                    Settled::Local { why, log } => return PrimaryOutcome::Local { why, log },
                    Settled::Stopped => {
                        Self::abandon(store, job_id);
                        return PrimaryOutcome::Stopped;
                    }
                },
                Look::Ended(state) => {
                    return Self::with_last_fault(format!("{job_id} ended {state:?}"), last_fault);
                }
            }
        }
    }

    fn abandon(store: &PostgresStore, job_id: &str) {
        if let Ok(Some(row)) = store.remote_job(job_id)
            && row.state() == RemoteJobState::Queued
        {
            let _ = store.remote_job_take_local(job_id, row.lease_epoch);
        }
    }

    fn settle_and_reclaim(
        &self,
        ctx: &FollowCtx<'_>,
        row: &RemoteJob,
        judged: &Judged,
        log_node: Option<&str>,
    ) -> Option<Result<Settlement, String>> {
        let settled = settle(ctx.store, row, judged);
        if let (Some(node), Err(e)) = (log_node, &settled) {
            if node.is_empty() {
                eprintln!("integrate: {}'s node gate {}: {e}", ctx.whose, row.job_id);
            } else {
                eprintln!(
                    "integrate: {}'s node gate {} on {node}: {e}",
                    ctx.whose, row.job_id
                );
            }
        }
        self.reclaim_if_settled(row, &settled, ctx.stopped);
        (!(ctx.stopped)()).then_some(settled)
    }

    fn completed(&self, ctx: &FollowCtx<'_>, row: &RemoteJob, deadline: Instant) -> Settled {
        let job_id = &row.job_id;
        let stored = match self.settings.spool.read_stored(
            job_id,
            row.lease_epoch,
            deadline,
            ctx.stopped,
        ) {
            Ok(_) | Err(Unread::Unreadable(_)) if (ctx.stopped)() => return Settled::Stopped,
            Ok(s) => s,
            Err(Unread::Unreadable(e)) => {
                if self
                    .settle_and_reclaim(ctx, row, &Judged::unreadable(e.clone()), Some(""))
                    .is_none()
                {
                    return Settled::Stopped;
                }
                return Settled::Local {
                    why: format!("{job_id}'s result cannot be read: {e}"),
                    log: String::new(),
                };
            }
            Err(Unread::Unreached(e)) => {
                return Settled::Local {
                    why: format!(
                        "{job_id}'s result could not be fetched through the admin bridge before the \
                         judging's deadline (its node is not struck): {e}"
                    ),
                    log: String::new(),
                };
            }
            Err(Unread::Stopped) => return Settled::Stopped,
        };
        let judged = judge_stored(&stored, ctx.given);
        let node = node_name_of(ctx.store, row, &stored);
        if (ctx.stopped)() {
            return Settled::Stopped;
        }
        if let Some(verdict) = judged.verdict.clone() {
            if names_no_work_failure(&verdict, ctx.test_database) {
                println!(
                    "integrate: {}: node {node}'s rejection on {job_id} names no \
                     failure of the work's: its strikes are not reset",
                    ctx.whose
                );
                if self.settings.fallback == Fallback::RemoteRequired {
                    return Settled::Local {
                        why: format!(
                            "node {node}'s rejection on {job_id} names no failure of the work's"
                        ),
                        log: redacted_log_tail(&stored.log),
                    };
                }
            } else if self
                .settle_and_reclaim(ctx, row, &judged, Some(&node))
                .is_none()
            {
                return Settled::Stopped;
            }
            let word = if verdict.accepted {
                "accepted"
            } else {
                "rejected"
            };
            return match belief(&judged, self.settings.believe_reject) {
                Some(rule) => {
                    println!(
                        "integrate: {}: node {node}'s verdict on {job_id} believed ({rule}): {word}",
                        ctx.whose
                    );
                    Settled::Believed(PrimaryOutcome::Believed(Box::new(Believed {
                        job_id: job_id.clone(),
                        env: node_env(&stored, &node),
                        given: ctx.given.clone(),
                        verdict,
                        belief: rule,
                        base_check: stored
                            .meta
                            .verdict_raw
                            .as_deref()
                            .and_then(gate::seen_base_check),
                    })))
                }
                None => Settled::Local {
                    why: format!(
                        "node {node} rejected it on {job_id}, a valid run (M3a believes only an \
                         acceptance): judged again here"
                    ),
                    log: redacted_log_tail(&stored.log),
                },
            };
        }
        let Some(settled) = self.settle_and_reclaim(ctx, row, &judged, None) else {
            return Settled::Stopped;
        };
        self.without_verdict(ctx, row, &stored, judged, &node, &settled)
    }

    fn without_verdict(
        &self,
        ctx: &FollowCtx<'_>,
        row: &RemoteJob,
        stored: &Stored,
        judged: Judged,
        node: &str,
        settled: &Result<Settlement, String>,
    ) -> Settled {
        let job_id = &row.job_id;
        match settled {
            Ok(Settlement::Fault(FaultOutcome::Applied { next, poison, .. })) => println!(
                "integrate: {}'s node gate {job_id} on {node}: {} ({}): strike {}, next {:?}{}",
                ctx.whose,
                judged.evidence,
                judged.reason,
                judged.strike,
                next,
                if *poison {
                    ", the job is the poison"
                } else {
                    ""
                }
            ),
            Ok(_) => {}
            Err(e) => eprintln!("integrate: {}'s node gate {job_id}: {e}", ctx.whose),
        }
        let log = redacted_log_tail(&stored.log);
        let why = format!(
            "node {node} gave no verdict to believe on {job_id}: {} ({})",
            judged.evidence, judged.reason
        );
        if matches!(
            settled,
            Ok(Settlement::Fault(FaultOutcome::Applied {
                next: FaultNext::Queued,
                ..
            }))
        ) {
            return Settled::Requeued { why, log };
        }
        if self.settings.fallback != Fallback::RemoteRequired
            || !inputs_verified(&stored.meta, ctx.given)
        {
            return Settled::Local { why, log };
        }
        let failure = judged.failure.filter(of_the_base);
        let base_check = stored
            .meta
            .verdict_raw
            .as_deref()
            .and_then(gate::seen_base_check);
        if failure.is_none() && base_check.is_none() {
            return Settled::Local { why, log };
        }
        Settled::Believed(PrimaryOutcome::Unjudged(Box::new(Unjudged {
            given: ctx.given.clone(),
            env: node_env(stored, node),
            why,
            failure,
            base_check,
            log,
        })))
    }

    pub(super) fn reclaim_if_settled(
        &self,
        row: &RemoteJob,
        settled: &Result<Settlement, String>,
        stopped: Stopped<'_>,
    ) {
        if settled.as_ref().is_ok_and(|s| s.closes_epoch()) {
            self.settings
                .spool
                .reclaim(&row.job_id, row.lease_epoch, stopped);
        }
    }

    pub(super) fn reclaim_orphans(store: &PostgresStore) {
        let queued = match store.remote_jobs_queued(RemoteJobKind::Gate) {
            Ok(q) => q,
            Err(e) => return eprintln!("integrate: the queued node gates not read: {e}"),
        };
        for orphan in queued {
            match store.remote_job_take_local(&orphan.job_id, orphan.lease_epoch) {
                Ok(true) => println!(
                    "integrate: node gate {} (task {:?}) queued by an earlier integrator: taken back",
                    orphan.job_id, orphan.task_id
                ),
                Ok(false) => {}
                Err(e) => eprintln!("integrate: node gate {} not taken back: {e}", orphan.job_id),
            }
        }
    }
}

pub(crate) const GRAFT_CONFIG_ENV: &str = "SPAWN_GRAFT_CONFIG";
const GRAFT_CONFIG_MAX_BYTES: u64 = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GraftRepoMode {
    Off {},
    Mirror {},
    Primary {},
}

impl GraftRepoMode {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "off" => Ok(Self::Off {}),
            "mirror" => Ok(Self::Mirror {}),
            "primary" => Ok(Self::Primary {}),
            other => Err(format!(
                "{GRAFT_CONFIG_ENV}: invalid mode {other:?} (expected \"off\" | \"mirror\" | \"primary\")"
            )),
        }
    }
}

pub(crate) struct GraftConfig {
    pub(crate) url: String,
    pub(crate) token: Option<zeroize::Zeroizing<String>>,
    pub(crate) signing_key: Option<zeroize::Zeroizing<String>>,
    pub(crate) default_mode: GraftRepoMode,
    pub(crate) repos: BTreeMap<String, GraftRepoMode>,
}

impl std::fmt::Debug for GraftConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraftConfig")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .field(
                "signing_key",
                &self.signing_key.as_ref().map(|_| "<hidden>"),
            )
            .field("default_mode", &self.default_mode)
            .field("repos", &self.repos)
            .finish()
    }
}

impl GraftConfig {
    pub(crate) fn mode_for(&self, owner: &str, repo: &str) -> GraftRepoMode {
        let exact = format!("{owner}/{repo}");
        if let Some(&m) = self.repos.get(&exact) {
            return m;
        }
        let wild = format!("{owner}/*");
        self.repos.get(&wild).copied().unwrap_or(self.default_mode)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGraftConfig {
    url: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    signing_key: Option<String>,
    #[serde(default)]
    default_mode: Option<String>,
    #[serde(default)]
    repos: BTreeMap<String, String>,
}

fn clean_graft_secret(
    key: &str,
    raw: Option<String>,
) -> Result<Option<zeroize::Zeroizing<String>>, String> {
    let Some(val) = raw.map(zeroize::Zeroizing::new) else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.contains(['\r', '\n', '\0']) {
        return Err(format!(
            "{GRAFT_CONFIG_ENV}: {key} contains invalid control bytes"
        ));
    }
    Ok(Some(if trimmed.len() == val.len() {
        val
    } else {
        zeroize::Zeroizing::new(trimmed.to_string())
    }))
}

pub(crate) fn load_graft_config(path_raw: &str) -> Result<GraftConfig, String> {
    let s = path_raw.trim();
    if s.is_empty() {
        return Err(format!("{GRAFT_CONFIG_ENV} is empty"));
    }
    let path = Path::new(s);
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|e| format!("{GRAFT_CONFIG_ENV} {}: {e}", path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("{GRAFT_CONFIG_ENV}: {e}"))?;
    if !meta.file_type().is_file()
        || meta.len() == 0
        || meta.len() > GRAFT_CONFIG_MAX_BYTES
        || !matches!(meta.mode() & 0o7777, 0o400 | 0o600)
    {
        return Err(format!(
            "{GRAFT_CONFIG_ENV}: must be non-empty <=16 KiB 0400/0600 regular JSON file"
        ));
    }
    let mut text = zeroize::Zeroizing::new(String::new());
    f.take(GRAFT_CONFIG_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{GRAFT_CONFIG_ENV}: {e}"))?;
    if text.len() as u64 > GRAFT_CONFIG_MAX_BYTES {
        return Err(format!("{GRAFT_CONFIG_ENV}: exceeds 16 KiB limit"));
    }
    let raw: RawGraftConfig =
        serde_json::from_str(&text).map_err(|e| format!("{GRAFT_CONFIG_ENV} invalid JSON: {e}"))?;
    let _ = parse_graft_url(&raw.url, GRAFT_CONFIG_ENV)?;
    let default_mode = match raw.default_mode.as_deref() {
        None => GraftRepoMode::Off {},
        Some(m) => GraftRepoMode::parse(m)?,
    };
    let mut repos = BTreeMap::new();
    for (scope, mode_raw) in raw.repos {
        validate_graft_repo_scope(&scope)?;
        repos.insert(scope, GraftRepoMode::parse(&mode_raw)?);
    }
    Ok(GraftConfig {
        url: raw.url.trim().trim_end_matches('/').to_string(),
        token: clean_graft_secret("token", raw.token)?,
        signing_key: clean_graft_secret("signing_key", raw.signing_key)?,
        default_mode,
        repos,
    })
}

fn is_valid_slug_part(v: &str) -> bool {
    !v.is_empty()
        && !matches!(v, "." | "..")
        && !v.contains("..")
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn validate_repo_slug(raw: &str) -> Result<(String, String), String> {
    let mut parts = raw.trim_matches('/').trim_end_matches(".git").split('/');
    let (Some(o), Some(n), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("invalid repo slug {raw:?}"));
    };
    if is_valid_slug_part(o) && is_valid_slug_part(n) {
        Ok((o.to_string(), n.to_string()))
    } else {
        Err(format!("invalid graft repo slug {o}/{n}"))
    }
}

fn validate_graft_repo_scope(scope: &str) -> Result<(), String> {
    if scope.trim() != scope || scope.starts_with('/') || scope.ends_with('/') {
        return Err(format!("{GRAFT_CONFIG_ENV}: invalid repo scope {scope:?}"));
    }
    if let Some(owner) = scope.strip_suffix("/*") {
        return is_valid_slug_part(owner)
            .then_some(())
            .ok_or_else(|| format!("{GRAFT_CONFIG_ENV}: invalid wildcard scope {scope:?}"));
    }
    if Path::new(scope)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("git"))
    {
        return Err(format!(
            "{GRAFT_CONFIG_ENV}: repo scope {scope:?} must be <owner>/<repo> without .git"
        ));
    }
    validate_repo_slug(scope).map(|_| ())
}

pub(crate) fn parse_graft_repo_slug(source: &str) -> Result<(String, String), String> {
    let s = source.trim().trim_end_matches('/').trim_end_matches(".git");
    let raw = ["https://", "http://", "ssh://"]
        .into_iter()
        .find_map(|p| s.strip_prefix(p))
        .and_then(|r| r.split_once('/').map(|(_, p)| p))
        .or_else(|| {
            s.split_once(':')
                .filter(|(l, _)| l.contains('@'))
                .map(|(_, p)| p)
        })
        .ok_or_else(|| format!("cannot derive <owner>/<repo> from {source}"))?;
    validate_repo_slug(raw)
}

pub(crate) fn resolve_graft_source_slug(source: &str) -> Option<(String, String)> {
    parse_graft_repo_slug(source).ok().or_else(|| {
        Path::new(source)
            .exists()
            .then(|| super::git_in(source, &["config", "--get", "remote.origin.url"]).ok())
            .flatten()
            .and_then(|u| parse_graft_repo_slug(&u).ok())
    })
}

/// Canonical Graft `change_id` for a Spawn task, shared by `agent_jobs::graft_bridge`
/// bundle/COB ingest and `integrate::upstream` `refs/for/<branch>` landing pushes.
pub(crate) fn graft_change_id(task_id: i64) -> String {
    format!("spawn-{task_id}")
}

/// Closed endpoint transport for Graft Control/Data Plane requests.
/// Cleartext `http://` is strictly restricted to loopback; remote hosts require `https://`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GraftEndpoint {
    LoopbackHttp(SocketAddr),
    Https(String),
}

pub(crate) fn parse_loopback_http_url(url: &str, url_env: &str) -> Result<SocketAddr, String> {
    let bad =
        || format!("{url_env} must be loopback http://127.0.0.1:<port> or http://[::1]:<port>");
    let addr: SocketAddr = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(bad)?
        .trim_end_matches('/')
        .parse()
        .map_err(|_| bad())?;
    (addr.ip().is_loopback() && addr.port() != 0)
        .then_some(addr)
        .ok_or_else(bad)
}

pub(crate) fn parse_graft_url(url: &str, url_env: &str) -> Result<GraftEndpoint, String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || trimmed.contains(['?', '#', '@'])
    {
        return Err(format!(
            "{url_env}: URL must be loopback http:// or verified https:// without userinfo/query"
        ));
    }
    if trimmed.starts_with("http://") {
        return parse_loopback_http_url(trimmed, url_env).map(GraftEndpoint::LoopbackHttp);
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(format!(
            "{url_env}: URL must start with https:// or loopback http://"
        ));
    };
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = if let Some(inner) = authority.strip_prefix('[') {
        let (h, tail) = inner
            .split_once(']')
            .ok_or_else(|| format!("{url_env}: invalid IPv6 host in {trimmed:?}"))?;
        if let Some(p) = tail.strip_prefix(':') {
            if p.parse::<u16>().map_or(true, |n| n == 0) {
                return Err(format!("{url_env}: invalid port in {trimmed:?}"));
            }
        } else if !tail.is_empty() {
            return Err(format!("{url_env}: invalid authority in {trimmed:?}"));
        }
        h
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if p.parse::<u16>().map_or(true, |n| n == 0) {
            return Err(format!("{url_env}: invalid port in {trimmed:?}"));
        }
        h
    } else {
        authority
    };
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return Err(format!("{url_env}: invalid https host in {trimmed:?}"));
    }
    if !path.is_empty()
        && path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(format!(
            "{url_env}: invalid https path prefix in {trimmed:?}"
        ));
    }
    Ok(GraftEndpoint::Https(trimmed.to_string()))
}

pub(crate) fn loopback_get_json(
    raw_url: &str,
    url_env: &str,
    path: &str,
    token: Option<&str>,
) -> Result<Vec<u8>, String> {
    graft_http_json("GET", raw_url, url_env, path, token, &[])
}

pub(crate) fn loopback_post_json(
    raw_url: &str,
    url_env: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>, String> {
    graft_http_json("POST", raw_url, url_env, path, token, body)
}

fn graft_http_json(
    method: &str,
    raw_url: &str,
    url_env: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>, String> {
    match parse_graft_url(raw_url, url_env)? {
        GraftEndpoint::LoopbackHttp(addr) => loopback_tcp_json(method, addr, path, token, body),
        GraftEndpoint::Https(base) => https_curl_json(method, &base, path, token, body),
    }
}

fn loopback_tcp_json(
    method: &str,
    addr: SocketAddr,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>, String> {
    use std::io::Write as _;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(15)));
    let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}Connection: close\r\n\r\n",
        body.len()
    );
    s.write_all(req.as_bytes())
        .and_then(|()| s.write_all(body))
        .map_err(|e| format!("write {path}: {e}"))?;
    let mut buf = Vec::new();
    s.take(1024 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {path}: {e}"))?;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let head = std::str::from_utf8(&buf[..split]).map_err(|_| "non-utf8 headers")?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1)?.parse::<u16>().ok())
        .unwrap_or(0);
    let data = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked_body(&buf[split + 4..])?
    } else {
        buf[split + 4..].to_vec()
    };
    if (200..300).contains(&status) {
        Ok(data)
    } else {
        Err(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(&data).trim()
        ))
    }
}

fn https_curl_json(
    method: &str,
    base: &str,
    path: &str,
    token: Option<&str>,
    body: &[u8],
) -> Result<Vec<u8>, String> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    struct TempFileGuard(std::path::PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let cfg_path = std::env::temp_dir().join(format!(
        "spawn-graft-curl-{}-{nanos}.cfg",
        std::process::id()
    ));
    let mut cfg = zeroize::Zeroizing::new(String::from(
        "header = \"Content-Type: application/json\"\nheader = \"Accept: application/json\"\nheader = \"Expect:\"\n",
    ));
    if let Some(tok) = token {
        let escaped = tok.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(cfg, "header = \"Authorization: Bearer {escaped}\"");
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true).mode(0o600);
    let mut f = opts
        .open(&cfg_path)
        .map_err(|e| format!("create graft curl config: {e}"))?;
    let _guard = TempFileGuard(cfg_path.clone());
    f.write_all(cfg.as_bytes())
        .map_err(|e| format!("write graft curl config: {e}"))?;
    drop(f);
    let full_url = format!("{base}{path}");
    let mut cmd = std::process::Command::new("curl");
    cmd.args([
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "5",
        "--max-time",
        "25",
        "-X",
        method,
        "--config",
    ])
    .arg(&cfg_path)
    .args(["--write-out", "\n%{http_code}"]);
    if method != "GET" {
        cmd.args(["--data-binary", "@-"]);
    }
    cmd.arg(&full_url)
        .stdin(if method == "GET" {
            std::process::Stdio::null()
        } else {
            std::process::Stdio::piped()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn curl: {e}"))?;
    if method != "GET"
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin
            .write_all(body)
            .map_err(|e| format!("write graft curl body: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("wait curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl {path} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let split = out
        .stdout
        .iter()
        .rposition(|&b| b == b'\n')
        .ok_or("curl response missing status code")?;
    let status = std::str::from_utf8(&out.stdout[split + 1..])
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(0);
    let data = out.stdout[..split].to_vec();
    if (200..300).contains(&status) {
        Ok(data)
    } else {
        Err(format!(
            "HTTP {status}: {}",
            String::from_utf8_lossy(&data).trim()
        ))
    }
}

fn decode_chunked_body(mut raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
        let len = usize::from_str_radix(
            std::str::from_utf8(&raw[..pos])
                .map_err(|_| "bad chunk")?
                .split(';')
                .next()
                .unwrap_or("")
                .trim(),
            16,
        )
        .map_err(|_| "bad chunk len")?;
        raw = &raw[pos + 2..];
        if len == 0 {
            return Ok(out);
        }
        if raw.len() < len + 2 {
            return Err("truncated chunk".to_string());
        }
        out.extend_from_slice(&raw[..len]);
        raw = &raw[len + 2..];
    }
    Err("unterminated chunked body".to_string())
}

#[cfg(test)]
#[path = "remote_d6_fallback_tests.rs"]
mod d6_fallback_tests;

#[cfg(test)]
pub(super) mod tests {
    #![allow(clippy::disallowed_methods)]
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt as _;

    use spawn_core::node_proto::codec::sha256_hex as core_sha256_hex;
    use spawn_core::node_proto::grant::{Grant, JobKind};
    use spawn_core::node_proto::json::OrderedMap;
    use spawn_core::node_proto::result::ResultInputs;
    use spawn_postgres::{FaultStrike, NodeEnroll};

    use super::*;

    pub(in crate::integrate) const BASE: &str = "1111111111111111111111111111111111111111";
    pub(in crate::integrate) const CANDIDATE: &str = "2222222222222222222222222222222222222222";
    const CONTROLLER: &str = "3333333333333333333333333333333333333333";
    const SCENARIOS: &str = "4444444444444444444444444444444444444444444444444444444444444444";
    pub(in crate::integrate) const SPEC_SHA: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    pub(in crate::integrate) struct Scratch(pub(in crate::integrate) PathBuf);

    impl Scratch {
        pub(in crate::integrate) fn new(case: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "spawn-remote-test-{case}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            super::remove_tree(&self.0);
        }
    }

    pub(in crate::integrate) fn job_inputs() -> Value {
        json!({"base": BASE, "candidate": CANDIDATE, "controller": CONTROLLER,
               "scenarios_sha256": SCENARIOS, "scenario": null})
    }

    pub(in crate::integrate) fn meta(
        job_id: &str,
        epoch: i64,
        exit: Option<i64>,
        verdict: Option<&str>,
        stdout: &str,
        stderr: &str,
        inputs: Option<&Value>,
    ) -> (ResultMeta, Vec<u8>) {
        let log = [stdout.as_bytes(), stderr.as_bytes()].concat();
        let meta = ResultMeta {
            v: 1,
            job_id: job_id.to_string(),
            lease_epoch: u64::try_from(epoch).unwrap(),
            exit_code: exit,
            signal: None,
            termination: Termination::Ran,
            seconds: 42,
            verdict_raw: verdict.map(|line| format!("{line}\n")),
            stdout_bytes: stdout.len() as u64,
            log_bytes: log.len() as u64,
            log_sha256: core_sha256_hex(&log),
            truncated: None,
            inputs: inputs.map(|v| serde_json::from_value::<ResultInputs>(v.clone()).unwrap()),
            env: Some(OrderedMap(vec![
                ("host".into(), "n252-host".into()),
                ("toolchain".into(), "rustc 1.95.0 x86_64".into()),
                ("node".into(), "n252".into()),
                ("tier".into(), "tmpfs-bwrap".into()),
            ])),
            wrapper_error: None,
            agent_return: None,
            tmpfs_peak_mb: None,
        };
        (meta, log)
    }

    fn stored(exit: Option<i64>, verdict: Option<&str>, stdout: &str, stderr: &str) -> Stored {
        let (meta, log) = meta(
            "gate-0123456789ab-k3x9q2ma",
            1,
            exit,
            verdict,
            stdout,
            stderr,
            Some(&job_inputs()),
        );
        Stored { meta, log }
    }

    pub(in crate::integrate) fn verdict_on(word: &str, base: &str, candidate: &str) -> String {
        format!(
            r#"{{"v":1,"verdict":"{word}","reason":"r","base":"{base}","candidate":"{candidate}"}}"#
        )
    }

    fn verdict(word: &str) -> String {
        verdict_on(word, BASE, CANDIDATE)
    }

    fn row(judged: &Judged) -> (&'static str, bool, Option<FaultNext>) {
        (judged.evidence, judged.strike, judged.next)
    }

    #[test]
    fn the_grant_env_is_the_gate_env_without_what_the_node_sets_or_any_database() {
        let mut gate_env: Vec<(String, String)> = gate::GATE_ENV
            .iter()
            .map(|name| ((*name).to_string(), format!("value-of-{name}")))
            .collect();
        gate_env.push((
            "SPAWN_DATABASE_URL".into(),
            ["postgres", "://", "owner@db.example/spawn"].concat(),
        ));
        gate_env.push(("ANTHROPIC_API_KEY".into(), "not-a-real-key".into()));
        gate_env.retain(|(name, _)| name != "SUPPLY_PA_DEPS");
        gate_env.push((
            "SUPPLY_PA_DEPS".into(),
            ["PostgreSQL", "://", "user@db.example/x"].concat(),
        ));
        let env = grant_env(&gate_env);
        for banned in NODE_OWNED_ENV
            .iter()
            .chain(NODE_SIZED_ENV.iter())
            .chain(LOCAL_ONLY_GATE_ENV.iter())
            .chain(&[
                "SPAWN_DATABASE_URL",
                "ANTHROPIC_API_KEY",
                "SUPPLY_PA_DEPS",
                "SPAWN_GATE_BIN",
            ])
        {
            assert!(!env.contains_key(*banned), "{banned} reaches the node");
        }
        assert!(
            env.values()
                .all(|v| !names_a_database(v) && !v.contains("not-a-real-key"))
        );
        assert!(
            env.keys()
                .all(|n| gate::GATE_ENV.contains(&n.as_str()) || GATE_FLAGS.contains(&n.as_str()))
        );
        assert_eq!(
            (env["LANG"].as_str(), env["SPAWN_GATE_MIN_FREE_GB"].as_str()),
            ("value-of-LANG", NODE_MIN_FREE_GB)
        );
        let grant = Grant {
            v: 1,
            job_id: "gate-0123456789ab-k3x9q2ma".into(),
            lease_epoch: 1,
            node_id: "a".repeat(64),
            kind: JobKind::Gate,
            expires_ms: 1,
            attempt: None,
            cost: None,
            timeout_s: None,
            inputs: None,
            env: Some(env.clone().into_iter().collect()),
            requires: None,
            artifact_urls: None,
        };
        grant.validate().unwrap();
        let bare = grant_env(&[]);
        assert_eq!((bare["LANG"].as_str(), bare.len()), ("C.UTF-8", 2));
    }

    #[test]
    fn outcomes_and_exit_2_to_5_matrix() {
        let inputs = job_inputs();
        let judge = |s: &Stored| judge_stored(s, &inputs);
        let accepted = judge(&stored(
            Some(0),
            Some(&verdict("accepted")),
            "| gate ok\n",
            "warn\n",
        ));
        assert_eq!(row(&accepted), ("accepted", false, None));
        let said = accepted.verdict.as_ref().unwrap();
        assert!(
            said.accepted && said.output.contains("! warn") && said.output.contains("| gate ok")
        );

        let rejected = judge(&stored(Some(0), Some(&verdict("rejected")), "", ""));
        assert_eq!(row(&rejected), ("rejected", false, None));
        assert!(!rejected.verdict.unwrap().accepted);

        let other = judge(&stored(
            Some(0),
            Some(&verdict_on("accepted", BASE, &"9".repeat(40))),
            "",
            "",
        ));
        assert_eq!(
            row(&other),
            ("unequal_inputs", true, Some(FaultNext::Queued))
        );
        assert!(other.verdict.is_none() && other.stated.as_deref() == Some("accepted"));

        let mut theirs = inputs.clone();
        theirs["scenarios_sha256"] = json!("5".repeat(64));
        let (m, log) = meta(
            "gate-0123456789ab-k3x9q2ma",
            1,
            Some(0),
            Some(&verdict("accepted")),
            "",
            "",
            Some(&theirs),
        );
        let unequal = judge(&Stored { meta: m, log });
        assert_eq!(
            row(&unequal),
            ("unequal_inputs", true, Some(FaultNext::Queued))
        );
        assert!(unequal.reason.contains("scenarios_sha256"));
        let (m, log) = meta(
            "gate-0123456789ab-k3x9q2ma",
            1,
            Some(0),
            Some(&verdict("accepted")),
            "",
            "",
            None,
        );
        assert_eq!(row(&judge(&Stored { meta: m, log })).0, "unequal_inputs");
    }

    #[test]
    fn outcomes_aborted_exit_2_to_5_and_no_room_matrix() {
        let inputs = job_inputs();
        let judge = |s: &Stored| judge_stored(s, &inputs);
        let none = judge(&stored(Some(0), None, "", ""));
        assert_eq!(row(&none), ("aborted", true, Some(FaultNext::Queued)));
        assert!(matches!(none.failure, Some(GateFailure::Aborted { .. })));
        let two = format!("{}\n{}", verdict("accepted"), verdict("rejected"));
        let slot =
            r#"{"v":1,"no_room":true,"check":"host scenario slot","waited_ms":5000,"budget":32}"#;
        for (exit, v, out, err, expected) in [
            (
                Some(0),
                Some(two.as_str()),
                "",
                "",
                ("aborted", true, Some(FaultNext::Queued)),
            ),
            (
                Some(2),
                None,
                "",
                "boom\n",
                ("aborted", true, Some(FaultNext::Queued)),
            ),
            (
                Some(3),
                None,
                "",
                "no bwrap\n",
                ("aborted", true, Some(FaultNext::Queued)),
            ),
            (
                Some(4),
                None,
                "| nothing\n",
                "",
                ("aborted", true, Some(FaultNext::Queued)),
            ),
            (
                Some(5),
                Some(slot),
                "",
                "",
                ("no_room_slot", false, Some(FaultNext::Queued)),
            ),
        ] {
            assert_eq!(row(&judge(&stored(exit, v, out, err))), expected);
        }

        let pair = "| check-x.sh exited 1, then 0 on the base: a harness error, not a verdict; \
                    the gate aborts\n| stage gate aborted 12ms base: check-x.sh again \
                    (unsolved needs two runs that agree)\n";
        let disagrees = judge(&stored(Some(4), None, pair, ""));
        assert_eq!(
            row(&disagrees),
            ("base_disagrees", true, Some(FaultNext::Queued))
        );
        assert!(matches!(
            disagrees.failure,
            Some(GateFailure::BaseDisagrees { .. })
        ));

        let disk = judge(&stored(
            Some(5),
            Some(
                r#"{"v":1,"no_room":true,"free_kb":10,"min_gb":8,"tmpdir":"/data01/spawn-node/w/0/t"}"#,
            ),
            "",
            "",
        ));
        assert_eq!(row(&disk), ("no_room", true, Some(FaultNext::Queued)));
        assert!(matches!(
            &disk.failure,
            Some(GateFailure::NoRoom { short: Shortfall::Disk { tmpdir, free_kb, .. }, .. })
                if tmpdir == "/data01/spawn-node/w/0/t" && *free_kb == 10
        ));
    }

    pub(in crate::integrate) fn store_result(results: &Path, meta: &ResultMeta, log: &[u8]) {
        let dir = results.join(format!("{}.{}", meta.job_id, meta.lease_epoch));
        std::fs::create_dir_all(&dir).unwrap();
        let mut line = meta.to_bytes();
        line.push(b'\n');
        std::fs::write(dir.join("meta.json"), line).unwrap();
        std::fs::write(dir.join("log"), log).unwrap();
    }

    pub(in crate::integrate) fn git(dir: &Path, args: &[&str]) -> String {
        let out = spawn_host::test_git_command()
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    pub(in crate::integrate) fn repository(dir: &Path) -> (PathBuf, String, String) {
        let seed = dir.join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(seed.join("a"), "base\n").unwrap();
        git(&seed, &["add", "a"]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        let base = git(&seed, &["rev-parse", "HEAD"]);
        std::fs::write(seed.join("b"), "candidate\n").unwrap();
        git(&seed, &["add", "b"]);
        git(&seed, &["commit", "-q", "-m", "candidate"]);
        let candidate = git(&seed, &["rev-parse", "HEAD"]);
        let repo = dir.join("source.git");
        let out = spawn_host::test_git_command()
            .args(["clone", "-q", "--bare"])
            .arg(&seed)
            .arg(&repo)
            .output()
            .unwrap();
        assert!(out.status.success());
        (repo, base, candidate)
    }

    pub(in crate::integrate) fn controller(dir: &Path) -> PathBuf {
        let ctl = dir.join("ctl");
        for sub in ["scripts/rsi", "rsi/scenarios/sub", "web"] {
            std::fs::create_dir_all(ctl.join(sub)).unwrap();
        }
        for (rel, body) in [
            ("scripts/rsi/gate.sh", "#!/bin/sh\nexit 0\n".to_string()),
            ("rsi/scenarios/check-ok.sh", "exit 0\n".into()),
            ("rsi/scenarios/sub/001.sh", "exit 0\n".into()),
            ("web/package-lock.json", "{\"lockfileVersion\":3}\n".into()),
            ("web/package.json", "{}\n".into()),
            (
                "rust-toolchain.toml",
                "[toolchain]\nchannel = \"1.95.0\"\n".into(),
            ),
            (".controller", format!("{CONTROLLER}\n")),
        ] {
            std::fs::write(ctl.join(rel), body).unwrap();
        }
        ctl
    }

    pub(in crate::integrate) fn plant_synthetic_gate_slot(ctl: &Path) {
        let bin = ctl.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut bytes = elf_header(EM_X86_64, ELFCLASS64, ELFDATA2LSB);
        bytes.extend_from_slice(b"-a4-synthetic-legacy-gate-slot\n");
        let path = bin.join("spawn-gate");
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn keyed_pack(artifacts: &Artifacts, ctl: &Path, at: &Path) -> (String, Published) {
        let scenarios = ctl.join("rsi/scenarios");
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key = controller_pack_key(ctl, CONTROLLER, &scenarios, at, &digest).unwrap();
        let published = artifacts
            .controller_pack(ctl, &scenarios, at, Some(&key), &|| false)
            .unwrap()
            .published;
        (key, published)
    }

    #[test]
    fn a_controller_entry_that_is_a_symlink_is_refused_never_followed() {
        let dir = Scratch::new("ctl-links");
        let outside = dir.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let secret = b"{\"outside\":true}\n";
        std::fs::write(outside.join("package-lock.json"), secret).unwrap();
        std::fs::write(
            outside.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"9.9.9\"\n",
        )
        .unwrap();
        let (outside_hex, _) = hash_reader(&mut &secret[..]).unwrap();
        let outside_digest = Digest::parse(&format!("sha256:{outside_hex}")).unwrap();
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let at = Path::new("rsi/scenarios");
        let refused = |ctl: &Path, what: &str| {
            let scenarios = ctl.join("rsi/scenarios");
            assert!(web_lock(ctl).expect_err(what).contains("symbolic link"));
            assert!(open_web_lock(ctl).is_err());
            assert!(open_regular_within(ctl, &WEB_LOCKS[0].1).is_err());
            assert!(controller_pack_key(ctl, CONTROLLER, &scenarios, at, "d").is_err());
            assert!(
                artifacts
                    .controller_pack(ctl, &scenarios, at, None, &|| false)
                    .is_err()
            );
        };
        let ctl = controller(&dir.0.join("lockfile"));
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("package-lock.json"),
            ctl.join("web/package-lock.json"),
        )
        .unwrap();
        refused(&ctl, "symlinked lockfile");

        let ctl = controller(&dir.0.join("web-dir"));
        std::fs::remove_dir_all(ctl.join("web")).unwrap();
        std::os::unix::fs::symlink(&outside, ctl.join("web")).unwrap();
        refused(&ctl, "symlinked web/");

        let ctl = controller(&dir.0.join("toolchain"));
        std::fs::remove_file(ctl.join("rust-toolchain.toml")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("rust-toolchain.toml"),
            ctl.join("rust-toolchain.toml"),
        )
        .unwrap();
        assert!(
            toolchain_channel(&ctl)
                .unwrap_err()
                .contains("symbolic link")
        );

        let ctl = controller(&dir.0.join("scripts"));
        std::fs::remove_dir_all(ctl.join("scripts")).unwrap();
        std::os::unix::fs::symlink(&outside, ctl.join("scripts")).unwrap();
        let scenarios = ctl.join("rsi/scenarios");
        assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, "d").is_err());
        assert!(
            artifacts
                .controller_pack(&ctl, &scenarios, at, None, &|| false)
                .is_err()
        );

        let ctl = controller(&dir.0.join("lock-dir"));
        std::fs::remove_file(ctl.join("web/package-lock.json")).unwrap();
        std::fs::create_dir(ctl.join("web/package-lock.json")).unwrap();
        assert!(
            open_regular_within(&ctl, &WEB_LOCKS[0].1)
                .is_err_and(|e| e.contains("not a regular file"))
        );
        assert!(
            open_web_lock(&ctl)
                .unwrap_err()
                .contains("not a regular file")
        );
        assert!(!artifacts.path_of(&outside_digest).exists());
    }

    pub(in crate::integrate) struct Ledger {
        pub(in crate::integrate) store: std::sync::Arc<PostgresStore>,
        seqs: RefCell<HashMap<String, i64>>,
        schema: spawn_postgres::testing::TestSchema,
    }

    impl Ledger {
        pub(in crate::integrate) fn new(case: &str) -> Self {
            let schema = spawn_postgres::testing::TestSchema::new(case);
            let store = schema.store();
            Self {
                store: std::sync::Arc::new(store),
                seqs: RefCell::new(HashMap::new()),
                schema,
            }
        }

        fn boot() -> &'static str {
            "00000000000000018796a5b4c3d2e1f0"
        }

        pub(in crate::integrate) fn enroll(&self, name: &str, seed: u8, holds: &Value) -> String {
            let spec = json!({"v": 1, "name": name, "holds": holds});
            let (token, pubkey) = ([seed; 32], [seed.wrapping_add(100); 32]);
            self.store
                .node_enroll_token(name, None, &token, 600_000)
                .unwrap();
            let enrolled = self
                .store
                .node_gw_enroll(
                    &NodeEnroll {
                        token_sha256: &token,
                        pubkey: &pubkey,
                        boot_id: Self::boot(),
                        spec_sha256: SPEC_SHA,
                        spec: &spec,
                    },
                    |ans| ans["ok"] == true,
                )
                .unwrap();
            assert!(enrolled.committed, "{}", enrolled.answer);
            enrolled.answer["node_id"].as_str().unwrap().to_string()
        }

        pub(in crate::integrate) fn beat(&self, node: &str) -> Vec<(String, i64)> {
            let seq = {
                let mut seqs = self.seqs.borrow_mut();
                let s = seqs.entry(node.to_string()).or_insert(0);
                *s += 1;
                *s
            };
            let body = json!({
                "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": SPEC_SHA,
                "capacities": {"gate_sandbox": {"free": 4, "total": 4}},
                "tmpfs_budget_mb": {"free": 262_144, "total": 262_144},
                "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer",
            });
            self.store
                .node_gw_beat(node, Self::boot(), seq, &body, |_| true)
                .unwrap()
                .answer["grants"]
                .as_array()
                .unwrap()
                .iter()
                .map(|g| {
                    (
                        g["job_id"].as_str().unwrap().to_string(),
                        g["lease_epoch"].as_i64().unwrap(),
                    )
                })
                .collect()
        }

        pub(in crate::integrate) fn complete(
            &self,
            results: &Path,
            node: &str,
            meta: &ResultMeta,
            log: &[u8],
        ) {
            store_result(results, meta, log);
            let line = meta.to_bytes();
            let mut result = serde_json::to_value(meta).unwrap();
            result["result_sha256"] = json!(core_sha256_hex(&line));
            result["log_bytes"] = json!(meta.log_bytes.to_string());
            let done = self
                .store
                .node_gw_result(
                    node,
                    &meta.job_id,
                    i64::try_from(meta.lease_epoch).unwrap(),
                    &result,
                    |_| true,
                )
                .unwrap();
            assert!(done.answer, "{} completes", meta.job_id);
        }

        pub(in crate::integrate) fn strikes(&self, name: &str) -> (i32, bool) {
            let node = self.store.node_v1(name).unwrap().unwrap();
            (node.host_fault_strikes, node.degraded)
        }

        pub(in crate::integrate) fn admin(&self) -> postgres::Client {
            let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls).unwrap();
            client
                .batch_execute(&format!("set search_path to {}", self.schema))
                .unwrap();
            client
        }

        pub(in crate::integrate) fn records(&self, kind: &str) -> Vec<Value> {
            self.admin()
                .query(
                    "select kind #> '{detail,record}' from spawn_events
                     where kind #>> '{detail,record,type}' = $1 order by id",
                    &[&kind],
                )
                .unwrap()
                .iter()
                .map(|r| r.get(0))
                .collect()
        }
    }

    const JUDGING: &str = "0123456789ab0123456789abcdef";

    fn gate_job(judging: &str) -> GateJob {
        GateJob {
            kind: RemoteJobKind::Gate,
            job_id: job_id("gate", CANDIDATE),
            judging_id: Some(judging.to_string()),
            task_id: Some(7),
            priority: None,
            repo: "spawn".into(),
            inputs: job_inputs(),
            env: grant_env(&[]),
            artifacts: Vec::new(),
            requires: BTreeMap::from([("pg".to_string(), "16".to_string())]),
            required_labels: Vec::new(),
        }
    }

    fn run_on(
        ledger: &Ledger,
        results: &Path,
        node: &str,
        job: &str,
        exit: Option<i64>,
        verdict: Option<&str>,
    ) -> (Judged, Option<FaultOutcome>) {
        let epoch = ledger
            .beat(node)
            .into_iter()
            .find(|(id, _)| id == job)
            .unwrap()
            .1;
        assert_eq!(
            step(&ledger.store, job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap(),
            Waited::Leased(epoch)
        );
        let (m, log) = meta(
            job,
            epoch,
            exit,
            verdict,
            "| out\n",
            "err\n",
            Some(&job_inputs()),
        );
        ledger.complete(results, node, &m, &log);
        let Waited::Completed(row) =
            step(&ledger.store, job, Instant::now(), DEFAULT_QUEUE_WAIT).unwrap()
        else {
            panic!("{job} not completed");
        };
        let stored = read_stored(results, job, row.lease_epoch).unwrap();
        let judged = judge_stored(&stored, &job_inputs());
        let outcome = settle(&ledger.store, &row, &judged).unwrap().fault();
        (judged, outcome)
    }

    #[test]
    fn remote_outcomes_on_the_ledger_strike_exclude_and_degrade() {
        let ledger = Ledger::new("remote_strikes");
        let results = Scratch::new("strikes-results");
        let node = ledger.enroll("n252", 1, &json!({"pg": "16"}));

        let room = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (judged, outcome) = run_on(&ledger, &results.0, &node, &room, Some(5), None);
        assert_eq!(row(&judged), ("aborted", true, Some(FaultNext::Queued)));
        assert!(matches!(judged.failure, Some(GateFailure::Aborted { .. })));
        assert_eq!(outcome.unwrap().strike(), FaultStrike::new(1));
        assert_eq!(
            ledger.store.remote_job(&room).unwrap().unwrap().state(),
            RemoteJobState::Queued
        );

        let two = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (_, outcome) = run_on(&ledger, &results.0, &node, &two, Some(2), None);
        assert_eq!(outcome.unwrap().strike(), FaultStrike::new(2));
        let job = ledger.store.remote_job(&two).unwrap().unwrap();
        assert_eq!(
            (job.state(), job.excluded_nodes),
            (RemoteJobState::Queued, vec![node.clone()])
        );
        let three = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let (_, outcome) = run_on(&ledger, &results.0, &node, &three, Some(3), None);
        assert_eq!(
            outcome.unwrap(),
            FaultOutcome::Applied {
                next: FaultNext::Queued,
                poison: false,
                strike: FaultStrike::new(3),
            }
        );
        assert_eq!(ledger.strikes("n252"), (3, true));
        enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        assert!(ledger.beat(&node).is_empty());
        assert!(
            ledger
                .store
                .node_admin("n252", spawn_postgres::NodeAction::Undrain)
                .unwrap()
        );
        assert_eq!(ledger.strikes("n252"), (0, false));

        let faults = ledger.records("remote_job.host_fault");
        assert_eq!(faults.len(), 3);
        for rec in faults.iter().chain(&ledger.records("remote_job.completed")) {
            assert!(rec.get("judging").is_none() && rec["proto"] == "node-v1");
        }
        for kind in ["task.gated", "task.halted", "task.shadow_gated"] {
            assert!(ledger.records(kind).is_empty(), "{kind}");
        }
    }

    #[test]
    fn a_job_no_node_leases_in_time_is_taken_back_by_the_primary() {
        let ledger = Ledger::new("remote_take_local");
        let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        assert_eq!(
            step(&ledger.store, &job, Instant::now(), Duration::from_secs(30)).unwrap(),
            Waited::Queued
        );
        assert_eq!(
            wait_for_lease(
                &ledger.store,
                &job,
                Duration::from_millis(300),
                Duration::from_millis(50)
            )
            .unwrap(),
            Waited::TakenLocal
        );
        assert_eq!(
            ledger.store.remote_job(&job).unwrap().unwrap().state(),
            RemoteJobState::FallbackLocal
        );
        assert_eq!(
            step(&ledger.store, &job, Instant::now(), Duration::ZERO).unwrap(),
            Waited::Ended(Some(RemoteJobState::FallbackLocal))
        );
        let node = ledger.enroll("n1", 3, &json!({"pg": "16"}));
        let leased = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let grants = ledger.beat(&node);
        assert_eq!(grants.len(), 1);
        assert_eq!(
            wait_for_lease(&ledger.store, &leased, Duration::ZERO, Duration::ZERO).unwrap(),
            Waited::Leased(grants[0].1)
        );
        assert_eq!(
            step(
                &ledger.store,
                "no-such-job-0000",
                Instant::now(),
                Duration::ZERO
            )
            .unwrap(),
            Waited::Ended(None)
        );
        assert_eq!(sweep(&ledger.store).unwrap().fenced, 0);
    }

    #[test]
    fn a_remote_required_judging_no_node_takes_is_refused_never_local() {
        let ledger = Ledger::new("remote_required");
        let dir = Scratch::new("remote-required");
        let primary = |fallback: Fallback| {
            Primary::new(
                PrimarySettings {
                    fallback,
                    believe_reject: false,
                    spool: Spool::Shared {
                        artifacts: dir.0.join("artifacts"),
                        results: dir.0.join("results"),
                    },
                    cargo_home: dir.0.join("cargo"),
                    queue_wait: Duration::from_millis(200),
                    every: Duration::from_millis(20),
                    limit: Duration::from_mins(1),
                },
                dir.0.join("work"),
            )
        };
        let scenarios = dir.0.join("scenarios");
        std::fs::create_dir_all(&scenarios).unwrap();
        let request = PrimaryRequest {
            task: Some(7),
            whose: "task 7".to_string(),
            priority: None,
            prefix: "gate",
            judging_id: Some(JUDGING.to_string()),
            repo: &dir.0,
            base: BASE,
            candidate: CANDIDATE,
            scenarios: &scenarios,
            scenario: None,
            gate_env: &[],
            test_database: false,
            d6_border: None,
            required_labels: &[],
        };
        let never = || false;
        assert!(matches!(
            primary(Fallback::RemoteRequired).judge(&ledger.store, &request, &never),
            PrimaryOutcome::Refused { why, .. } if why.contains("not queued")
        ));
        assert!(matches!(
            primary(Fallback::FallbackLocal).judge(&ledger.store, &request, &never),
            PrimaryOutcome::Local { .. }
        ));
        let remote_required = primary(Fallback::RemoteRequired);
        let job = enqueue(&ledger.store, &gate_job(JUDGING)).unwrap();
        let followed =
            remote_required.follow(&ledger.store, "task 7", &job, &job_inputs(), false, &never);
        assert!(matches!(
            remote_required.settings.fallback.apply(followed),
            PrimaryOutcome::Refused { why, .. } if why.contains("taken back")
        ));
        assert_eq!(
            ledger.store.remote_job(&job).unwrap().unwrap().state(),
            RemoteJobState::FallbackLocal
        );
    }

    fn elf_header(machine: u16, class: u8, data: u8) -> Vec<u8> {
        let mut h = vec![0u8; GATE_HEADER_PROBE];
        h[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        h[4] = class;
        h[5] = data;
        h[18..20].copy_from_slice(&machine.to_le_bytes());
        h
    }

    fn plant_v4_gate_set(ctl: &Path) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        std::fs::create_dir_all(ctl.join("bin")).unwrap();
        std::fs::create_dir_all(ctl.join("deploy/gate")).unwrap();
        let make = |mach: u16, tag: &[u8]| [elf_header(mach, 2, 1), tag.to_vec()].concat();
        let legacy = make(62, b"-cr2-key-v4-legacy-slot-7f3a9c\n");
        let x86 = make(62, b"-cr2-key-v4-x86_64-slot-8b2d1e\n");
        let arm = make(183, b"-cr2-key-v4-aarch64-slot-9c4f07\n");
        let (x86_sha, x86_size) = hash_reader(&mut &x86[..]).unwrap();
        let (arm_sha, arm_size) = hash_reader(&mut &arm[..]).unwrap();
        let manifest_bytes = cr2_pin_manifest(&x86_sha, x86_size, &arm_sha, arm_size);
        for (rel, bytes, mode) in [
            ("bin/spawn-gate", &legacy[..], 0o755),
            ("bin/spawn-gate-linux-x86_64", &x86[..], 0o755),
            ("bin/spawn-gate-linux-aarch64", &arm[..], 0o755),
            ("deploy/gate/pin-manifest.json", &manifest_bytes[..], 0o644),
        ] {
            let p = ctl.join(rel);
            std::fs::write(&p, bytes).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        (legacy, x86, arm, manifest_bytes)
    }

    fn assert_pack_entries(pack_path: &Path, expected: &[(&str, &str, &[u8])]) {
        let out = Command::new("tar")
            .args(["--numeric-owner", "-tvf"])
            .arg(pack_path)
            .output()
            .unwrap();
        assert!(out.status.success());
        let listing: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        for &(member, mode_prefix, bytes) in expected {
            let line = listing
                .iter()
                .find(|l| l.split_whitespace().last() == Some(member))
                .unwrap();
            assert!(line.starts_with(mode_prefix), "{member}: {line}");
            let ext = Command::new("tar")
                .args(["-xOf"])
                .arg(pack_path)
                .arg(member)
                .output()
                .unwrap();
            assert!(ext.status.success() && ext.stdout == bytes, "{member}");
        }
    }

    #[test]
    fn controller_pack_key_v4_covers_all_three_gate_slots_and_manifest() {
        let dir = Scratch::new("gate-slots-key-v4");
        let ctl = controller(&dir.0);
        let artifacts = Artifacts::new(dir.0.join("artifacts"));
        let (at, scenarios) = (Path::new("rsi/scenarios"), ctl.join("rsi/scenarios"));
        let digest = super::super::inputs::scenarios_sha256(&scenarios).unwrap();
        let key_of = || controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap();

        let key_absent = key_of();
        assert_eq!(key_absent.len(), 64);
        let bare_err = artifacts
            .controller_pack(&ctl, &scenarios, at, None, &|| false)
            .unwrap_err();
        assert!(bare_err.contains("carries no gate binary"));
        for slot in [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
        ] {
            assert!(bare_err.contains(slot), "{slot}: {bare_err}");
        }

        let (legacy_bytes, x86_bytes, arm_bytes, manifest_bytes) = plant_v4_gate_set(&ctl);
        let key_all = key_of();
        assert_ne!(key_all, key_absent);
        assert_ne!(
            key_all,
            controller_pack_key_legacy_v3(&ctl, CONTROLLER, &scenarios, at, &digest).unwrap()
        );
        let (key_packed, published) = keyed_pack(&artifacts, &ctl, at);
        assert_eq!(key_packed, key_all);
        assert_pack_entries(
            &artifacts.path_of(&published.digest),
            &[
                ("bin/spawn-gate", "-rwxr-xr-x", &legacy_bytes),
                ("bin/spawn-gate-linux-x86_64", "-rwxr-xr-x", &x86_bytes),
                ("bin/spawn-gate-linux-aarch64", "-rwxr-xr-x", &arm_bytes),
                (
                    "deploy/gate/pin-manifest.json",
                    "-rw-r--r--",
                    &manifest_bytes,
                ),
            ],
        );

        let (bin, manifest) = (ctl.join("bin"), ctl.join("deploy/gate/pin-manifest.json"));
        for (path, mutated, orig) in [
            (
                bin.join("spawn-gate"),
                &b"#!/bin/sh\necho legacy-changed\n"[..],
                &legacy_bytes[..],
            ),
            (
                bin.join("spawn-gate-linux-aarch64"),
                b"#!/bin/sh\necho arm-changed\n",
                &arm_bytes[..],
            ),
            (
                manifest.clone(),
                br#"{"schema":1,"version":"v0.2.0"}"#,
                &manifest_bytes[..],
            ),
        ] {
            std::fs::write(&path, mutated).unwrap();
            assert_ne!(key_of(), key_all);
            std::fs::write(&path, orig).unwrap();
            assert_eq!(key_of(), key_all);
        }
        let x86_path = bin.join("spawn-gate-linux-x86_64");
        std::fs::set_permissions(&x86_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_ne!(key_of(), key_all);
        std::fs::set_permissions(&x86_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(key_of(), key_all);

        let arm_path = bin.join("spawn-gate-linux-aarch64");
        std::fs::remove_file(&arm_path).unwrap();
        assert_ne!(key_of(), key_all);
        std::fs::write(&arm_path, &arm_bytes).unwrap();
        std::fs::set_permissions(&arm_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(key_of(), key_all);

        for rel in [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
            "deploy/gate/pin-manifest.json",
        ] {
            std::fs::remove_file(ctl.join(rel)).unwrap();
        }
        assert_eq!(key_of(), key_absent);

        for (target, link) in [
            (dir.0.join("outside-gate-arm"), arm_path),
            (dir.0.join("outside-manifest"), manifest),
        ] {
            std::os::unix::fs::symlink(target, &link).unwrap();
            assert!(controller_pack_key(&ctl, CONTROLLER, &scenarios, at, &digest).is_err());
            assert!(
                artifacts
                    .controller_pack(&ctl, &scenarios, at, None, &|| false)
                    .is_err()
            );
            std::fs::remove_file(&link).unwrap();
        }
    }

    const CR2_SYNTH_X86_SHA: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const CR2_SYNTH_ARM_SHA: &str =
        "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn cr2_pin_manifest(x86_sha: &str, x86_size: u64, arm_sha: &str, arm_size: u64) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "repo": "thinkseek/spawn-gate",
            "version": "v0.3.0",
            "release_url": "https://github.com/thinkseek/spawn-gate/releases/tag/v0.3.0",
            "commit_sha": "ca45fbf026bb5eb2c70bd2e63b9a6fa81bb69ae6",
            "tag_object_sha": "c15794339b58ec0ffa97a5c67b2f13f10743f9ff",
            "linking": "static-musl",
            "assets": {
                "linux-x86_64": {
                    "spawn-gate": { "sha256": x86_sha, "size": x86_size },
                    "spawn-check": { "sha256": "3fb703e2b8a367d76c70def2d3e792a362c168981981f7d9eaf46f9fd5e736fa", "size": 3_730_648u64 }
                },
                "linux-aarch64": {
                    "spawn-gate": { "sha256": arm_sha, "size": arm_size },
                    "spawn-check": { "sha256": "4e1c308983c118926585de3409f8ab468b886710d7a1d2a8548fc629c9189b4c", "size": 3_289_072u64 }
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn gate_targets_pin_manifest_and_rc8_env_compat() {
        for (machine, arch, arch_str) in [
            (EM_X86_64, GateTargetArch::X86_64, "x86_64"),
            (EM_AARCH64, GateTargetArch::Aarch64, "aarch64"),
        ] {
            let t =
                parse_packed_gate_target(&elf_header(machine, ELFCLASS64, ELFDATA2LSB)).unwrap();
            assert_eq!(
                t,
                PackedGateTarget {
                    os: GateTargetOs::Linux,
                    arch
                }
            );
            let req = gate_target_requires(t);
            assert_eq!(
                (req["os"].as_str(), req["arch"].as_str()),
                ("linux", arch_str)
            );
        }

        let good = cr2_pin_manifest(
            "aafb3ee2573759f39c0e0364b3b6d3869f7b2cdbdad2e164c73e9a03bc0c7053",
            4_604_368,
            "e4c3de9d8bb6748dcf5c555712ec8e5c0925408e338687c9584ca28223da0425",
            4_105_192,
        );
        let pins = parse_gate_pin_manifest(&good).unwrap();
        let live =
            parse_gate_pin_manifest(include_bytes!("../../../../deploy/gate/pin-manifest.json"))
                .expect("repo deploy/gate/pin-manifest.json must match remote.rs pin");
        assert_eq!(live.len(), 2);
        let x86 = &pins[&GateTargetArch::X86_64];
        assert_eq!(
            x86.sha256,
            "aafb3ee2573759f39c0e0364b3b6d3869f7b2cdbdad2e164c73e9a03bc0c7053"
        );
        assert_eq!(
            (x86.size, pins[&GateTargetArch::Aarch64].size),
            (4_604_368, 4_105_192)
        );
        for (raw, needle) in [
            (b"not json".to_vec(), "not valid JSON"),
            (
                br#"{"schema":1}"#.to_vec(),
                "top-level keys must be exactly",
            ),
            (
                br#"{"assets":{}}"#.to_vec(),
                "top-level keys must be exactly",
            ),
            (
                cr2_pin_manifest(&"A".repeat(64), 1, CR2_SYNTH_ARM_SHA, 2),
                "64 lowercase hex characters",
            ),
            (
                cr2_pin_manifest("deadbeef", 1, CR2_SYNTH_ARM_SHA, 2),
                "64 lowercase hex characters",
            ),
            (
                cr2_pin_manifest(CR2_SYNTH_X86_SHA, 0, CR2_SYNTH_ARM_SHA, 2),
                "size must be positive",
            ),
        ] {
            assert!(
                parse_gate_pin_manifest(&raw).unwrap_err().contains(needle),
                "{needle}"
            );
        }
    }

    #[test]
    fn gate_rc8_env_compat_and_missing_bin_diagnostic() {
        let sample = vec![
            (
                "SPAWN_GATE_IMPACTED_CRATES".into(),
                "spawn-cli,spawn-postgres".into(),
            ),
            ("LANG".into(), "C.UTF-8".into()),
        ];
        let old = grant_env_compat(&sample, false);
        assert!(!old.contains_key("SPAWN_GATE_IMPACTED_CRATES"));
        assert_eq!(old.get("LANG").map(String::as_str), Some("C.UTF-8"));
        assert!(old.contains_key("SPAWN_GATE_MIN_FREE_GB"));
        assert_eq!(
            grant_env_compat(&sample, true)
                .get("SPAWN_GATE_IMPACTED_CRATES")
                .map(String::as_str),
            Some("spawn-cli,spawn-postgres")
        );
        let enabled = |v: Option<&str>| {
            new_node_gate_env_enabled(move |n| {
                (n == NEW_NODE_GATE_ENV_SWITCH)
                    .then(|| v.map(str::to_string))
                    .flatten()
            })
        };
        assert!(enabled(Some("1")) && enabled(Some(" 1 ")));
        for off in [Some("0"), Some("yes"), Some(""), None] {
            assert!(!enabled(off));
        }
        let msg = controller_gate_bin_missing_diagnostic(Path::new(
            "/data01/spawn-rsi/controllers/spawn-deadbeef",
        ));
        for needle in [
            "bin/spawn-gate",
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
            "exit 3",
            "deploy/controller.sh build",
            "gate-fetch.sh",
            "SPAWN_GATE_BIN",
            "spawn-deadbeef",
        ] {
            assert!(msg.contains(needle), "{needle}: {msg}");
        }
    }

    #[test]
    fn adaptive_gate_tmpfs_mb_scales_small_repos_and_preserves_large_headroom() {
        let s = |peak_mb, requested_mb, overflowed| GateTmpfsSample {
            peak_mb,
            requested_mb,
            overflowed,
        };
        assert_eq!(adaptive_gate_tmpfs_mb(&[]), ADAPTIVE_TMPFS_DEFAULT_MB);
        // Small repo (e.g. PA peaking at ~283 MiB) fits inside 4 GiB usable -> 4 GiB grant.
        assert_eq!(
            adaptive_gate_tmpfs_mb(&[s(Some(283), 24_576, false)]),
            4_096
        );
        // Repo peaking at 2023 MiB needs 4779 MiB usable (>4 GiB) -> adds 4 GiB host headroom
        // -> 12 GiB grant (8 GiB mounted usable), never the 8 GiB dead-zone (4 GiB mounted).
        assert_eq!(
            adaptive_gate_tmpfs_mb(&[s(Some(2_023), 8_192, false)]),
            12_288
        );
        // Medium repo (5 GiB peak) needs 9250 MiB usable -> +4 GiB headroom -> 16 GiB grant (12 GiB mounted).
        assert_eq!(
            adaptive_gate_tmpfs_mb(&[s(Some(5_000), 16_384, false)]),
            16_384
        );
        // Large repo (Spawn peaking at 55 GiB) needs 86538 MiB usable -> +4 GiB headroom -> 92 GiB grant.
        assert_eq!(
            adaptive_gate_tmpfs_mb(&[s(Some(55_000), 81_920, false)]),
            94_208
        );
        // Overflow escalates mounted usable MiB by 1.5x (strictly past the 4 GiB == 8 GiB dead-zone).
        assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 4_096, true)]), 12_288);
        assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 8_192, true)]), 12_288);
        assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 12_288, true)]), 16_384);
        assert_eq!(adaptive_gate_tmpfs_mb(&[s(None, 16_384, true)]), 24_576);
        // Fleet-advertised l0_headroom_mb (e.g. 8 GiB) shifts grant without magic constants.
        assert_eq!(
            adaptive_gate_tmpfs_mb_for(&[s(Some(5_000), 16_384, false)], 8_192),
            20_480
        );
        // L1 spill reporting real peak jumps straight to peak-derived grant in 1 step.
        assert_eq!(
            adaptive_gate_tmpfs_mb_for(&[s(Some(22_528), 12_288, true)], 4_096),
            49_152
        );
        // Ceiling clamp holds.
        assert_eq!(
            adaptive_gate_tmpfs_mb(&[s(Some(300_000), 262_144, false)]),
            ADAPTIVE_TMPFS_CEILING_MB
        );

        // GateJob::spec_with_tmpfs_mb must keep SPAWN_GATE_MIN_FREE_GB below tmpfs_mb
        // so small-repo 4 GiB / 8 GiB grants never trigger spawn-node `floor_over_cap`.
        let job = GateJob {
            job_id: "gate-test-0001".to_string(),
            kind: RemoteJobKind::Gate,
            judging_id: None,
            task_id: None,
            priority: None,
            repo: "pa".to_string(),
            inputs: json!({"base": "0".repeat(40)}),
            env: grant_env(&[]),
            artifacts: Vec::new(),
            requires: BTreeMap::new(),
            required_labels: Vec::new(),
        };
        for (tmpfs_mb, want_floor) in [
            (4_096, "2"),
            (8_192, "2"),
            (12_288, "4"),
            (16_384, "6"),
            (20_480, "8"),
            (81_920, "8"),
        ] {
            let spec = job.spec_with_tmpfs_mb(tmpfs_mb);
            assert_eq!(
                spec.spec["env"]["SPAWN_GATE_MIN_FREE_GB"].as_str(),
                Some(want_floor),
                "tmpfs_mb={tmpfs_mb}"
            );
        }
    }
}
