//! Loopback admin bridge (`/internal/v1/*`) for artifact uploads, result
//! reads/deletes, and node terminal relay handshakes.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, TcpListener};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest as _, Sha256};
use spawn_cas::Digest;
use spawn_node_proto::codec::{hex, parse_decimal};
use spawn_node_proto::terminal_bridge::{
    ADMIN_RELAY_SUBPROTOCOL, AdminRpcBody, BridgeAttachMode, BridgeRpcCommand, BridgeRpcError,
    BridgeScope, GUARDIAN_RPC_LOCAL, MAX_BRIDGE_WS_PAYLOAD, is_safe_local_terminal,
    is_safe_node_name,
};
use spawn_node_proto::{is_job_id, json as proto_json};

use crate::artifacts::{self, MAX_MANIFEST, REGISTRY_MANIFEST};
use crate::config::read_strict_secret_file;
use crate::http::{self, Body, HandleOutcome, Request, Response, UpgradeResponse};
use crate::results::{self, InFlight};
use crate::s3_offload::S3Offload;
use crate::terminal_bridge::{AttachRequest, TerminalBridge};

/// Admin route prefix (never served on the public node listener).
pub const PREFIX: &str = "/internal/";
const ARTIFACTS: &str = "/internal/v1/artifacts/";
const MANIFEST: &str = "/internal/v1/registry-manifest";
const RESULTS: &str = "/internal/v1/results/";
const RESULTS_LIST: &str = "/internal/v1/results";
const TERMINALS_LIST: &str = "/internal/v1/terminals";
const TERMINALS_PREFIX: &str = "/internal/v1/terminals/";
/// Maximum result entries returned per listing page.
pub const RESULTS_PAGE: usize = 1000;
/// Response header carrying artifact size on `HEAD`.
pub const HEADER_ARTIFACT_SIZE: &str = "Spawn-Artifact-Size";
/// Maximum accepted artifact upload size (16 GiB).
pub const MAX_ARTIFACT: u64 = 16 * 1024 * 1024 * 1024;
/// Minimum bearer token byte length.
pub const MIN_TOKEN: usize = 16;
/// Maximum bearer token file length.
pub const MAX_TOKEN_FILE: u64 = 4096;
/// Result filenames readable through the admin bridge.
pub const RESULT_FILES: [&str; 4] = [results::META, results::LOG, "verdict", results::BUNDLE];
/// Worker thread count for the admin listener.
pub const WORKERS: usize = 16;
/// Maximum concurrent blocking terminal calls on the admin listener.
pub const MAX_CONCURRENT_TERMINAL_CALLS: usize = 8;
/// Maximum concurrent long terminal waits exceeding 15s.
pub const MAX_CONCURRENT_LONG_TERMINAL_WAITS: usize = 4;
const LONG_TERMINAL_WAIT_THRESHOLD: Duration = Duration::from_secs(15);
const SCRATCH_PREFIX: &str = ".admin-";
const SCRATCH_DIR: &str = ".tmp";
const LOCK_NAME: &str = ".admin.lock";

fn absent(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || Errno::from_io_error(error)
            .is_some_and(|e| [Errno::NOENT, Errno::LOOP, Errno::ISDIR, Errno::NOTDIR].contains(&e))
}

/// Bearer token stored only as its SHA-256 digest (never printed).
#[derive(Clone, PartialEq, Eq)]
pub struct AdminToken([u8; 32]);

impl std::fmt::Debug for AdminToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdminToken(<hidden>)")
    }
}

impl AdminToken {
    /// Validates and hashes a token of at least [`MIN_TOKEN`] visible ASCII bytes.
    pub fn new(secret: &str) -> Result<Self, String> {
        if secret.len() < MIN_TOKEN {
            return Err(format!("the admin token is shorter than {MIN_TOKEN} bytes"));
        }
        if !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("the admin token holds a byte that is not visible ASCII".to_string());
        }
        Ok(Self(Sha256::digest(secret.as_bytes()).into()))
    }

    /// Loads a token from a mode-`0400`/`0600`, non-symlink regular file.
    pub fn load(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let text = read_strict_secret_file(
            path,
            &format!("admin token file {shown}"),
            MAX_TOKEN_FILE,
            false,
        )?;
        Self::new(text.trim()).map_err(|why| format!("admin token file {shown}: {why}"))
    }

    /// Constant-time SHA-256 digest comparison.
    pub fn matches(&self, presented: &[u8]) -> bool {
        let digest: [u8; 32] = Sha256::digest(presented).into();
        let differ = self
            .0
            .iter()
            .zip(digest.iter())
            .fold(0_u8, |acc, (a, b)| acc | (a ^ b));
        std::hint::black_box(differ) == 0
    }
}

struct SlotPermit<'a>(&'a AtomicUsize);

impl<'a> SlotPermit<'a> {
    fn try_acquire(counter: &'a AtomicUsize, cap: usize) -> Option<Self> {
        counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < cap).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for SlotPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

/// Loopback admin bridge over artifacts, results, and optional terminal bridge.
#[derive(Debug)]
pub struct Admin {
    artifacts: PathBuf,
    results: PathBuf,
    token: AdminToken,
    in_flight: Arc<InFlight>,
    bridge: Option<Arc<TerminalBridge>>,
    s3_offload: Option<Arc<S3Offload>>,
    terminal_inflight: AtomicUsize,
    terminal_long_waits: AtomicUsize,
}

fn scratch_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{SCRATCH_PREFIX}{tag}-{}-{}-{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct Scratch {
    dir: OwnedFd,
    name: String,
    kept: bool,
}

fn open_file_at(at: impl AsFd, name: impl rustix::path::Arg, access: OFlags) -> io::Result<File> {
    Ok(File::from(rustix::fs::openat(
        at,
        name,
        access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?))
}

impl Scratch {
    fn read_back(&self, most: u64) -> io::Result<Vec<u8>> {
        let file = open_file_at(&self.dir, self.name.as_str(), OFlags::RDONLY)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the scratch file is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(most + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    fn persist(mut self, dir: &OwnedFd, name: &str) -> io::Result<()> {
        rustix::fs::renameat(&self.dir, self.name.as_str(), dir, name)?;
        self.kept = true;
        rustix::fs::fsync(dir)?;
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.kept {
            let _ = rustix::fs::unlinkat(&self.dir, self.name.as_str(), AtFlags::empty());
        }
    }
}

fn open_dir(at: impl AsFd, name: impl rustix::path::Arg) -> io::Result<OwnedFd> {
    Ok(rustix::fs::openat(
        at,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn make_dir(at: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
    match rustix::fs::mkdirat(at, name, mode) {
        Ok(()) => rustix::fs::fsync(at)?,
        Err(errno) if errno == Errno::EXIST => {}
        Err(errno) => return Err(errno.into()),
    }
    open_dir(at, name)
}

/// True when `path` is non-empty, has no trailing `/`, and contains no `.` or `..` segment.
pub fn plain_dir(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = path.as_os_str().as_bytes();
    !bytes.is_empty()
        && !bytes.ends_with(b"/")
        && bytes.split(|&b| b == b'/').all(|s| s != b"." && s != b"..")
}

fn plain_root(artifacts: &Path) -> io::Result<()> {
    plain_dir(artifacts).then_some(()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the artifacts' directory has a `.` or `..` component or a trailing /",
        )
    })
}

fn open_root(artifacts: &Path) -> io::Result<OwnedFd> {
    plain_root(artifacts)?;
    open_dir(CWD, artifacts)
}

/// Exclusive `flock` guard over `<artifacts>/.admin.lock`.
#[derive(Debug)]
pub struct ScratchLock {
    held: File,
}

impl Drop for ScratchLock {
    fn drop(&mut self) {
        let _ = self.held.unlock();
    }
}

/// Claims `<artifacts>/.admin.lock` exclusively and sweeps leftover `.admin-*` scratch files.
pub fn claim_scratch(artifacts: &Path) -> io::Result<(ScratchLock, usize)> {
    plain_root(artifacts)?;
    std::fs::create_dir_all(artifacts)?;
    let root = open_root(artifacts)?;
    let tmp = make_dir(&root, SCRATCH_DIR)?;
    let label = format!("{}/{LOCK_NAME}", artifacts.display());
    let file = results::lock_regular_file(
        File::from(rustix::fs::openat(
            &root,
            LOCK_NAME,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?),
        &label,
        &format!("{label} is held by another gateway's admin bridge"),
    )?;
    let mut removed = 0;
    for entry in rustix::fs::Dir::read_from(&tmp)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_ok_and(|n| n.starts_with(SCRATCH_PREFIX))
        {
            continue;
        }
        let stat = rustix::fs::statat(&tmp, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
            rustix::fs::unlinkat(&tmp, entry.file_name(), AtFlags::empty())?;
            removed += 1;
        }
    }
    Ok((ScratchLock { held: file }, removed))
}

fn json(status: u16, value: &serde_json::Value) -> Response {
    Response::bytes(status, value.to_string().into_bytes())
        .header("Content-Type", "application/json")
}

fn error(status: u16, word: &str) -> Response {
    json(status, &serde_json::json!({ "error": word }))
}

fn framing(request: &Request<'_>) -> Result<Option<u64>, Response> {
    if request.header_count("Transfer-Encoding") > 0 {
        return Err(error(400, "transfer_encoding"));
    }
    match request.header_count("Content-Length") {
        0 => Ok(None),
        1 => request
            .header("Content-Length")
            .and_then(|v| parse_decimal(v).ok())
            .map(Some)
            .ok_or_else(|| error(400, "content_length")),
        _ => Err(error(400, "content_length")),
    }
}

fn results_query(target: &str) -> Option<&str> {
    let rest = target.strip_prefix(RESULTS_LIST)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('?')
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Page<'a> {
    after: Option<&'a str>,
    limit: usize,
}

impl<'a> Page<'a> {
    fn parse(query: &'a str) -> Result<Self, &'static str> {
        let (mut after, mut limit, mut limited) = (None, RESULTS_PAGE, false);
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            match pair.split_once('=') {
                Some(("after", name)) if after.is_none() => {
                    if result_name(name).is_none() {
                        return Err("bad_after");
                    }
                    after = Some(name);
                }
                Some(("limit", count)) if !limited => {
                    limit = parse_decimal(count)
                        .ok()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| (1..=RESULTS_PAGE).contains(n))
                        .ok_or("bad_limit")?;
                    limited = true;
                }
                _ => return Err("bad_query"),
            }
        }
        Ok(Self { after, limit })
    }

    fn cut<E>(
        &self,
        mut names: Vec<String>,
        mut keep: impl FnMut(&str) -> Result<bool, E>,
    ) -> Result<(Vec<String>, Option<String>), E> {
        names.sort_unstable();
        let mut candidates = names
            .into_iter()
            .filter(|n| self.after.is_none_or(|a| n.as_str() > a));
        let mut page = Vec::new();
        while page.len() < self.limit {
            let Some(name) = candidates.next() else {
                return Ok((page, None));
            };
            if keep(&name)? {
                page.push(name);
            }
        }
        let next = candidates.next().and_then(|_| page.last().cloned());
        Ok((page, next))
    }
}

fn result_name(name: &str) -> Option<(&str, u64)> {
    let (job, epoch) = name.rsplit_once('.')?;
    let epoch = parse_decimal(epoch).ok()?;
    is_job_id(job).then_some((job, epoch))
}

fn bodiless(len: Option<u64>, f: impl FnOnce() -> Response) -> Response {
    match len {
        None | Some(0) => f(),
        Some(_) => error(400, "unexpected_body"),
    }
}

fn bridge_result_response<T: serde::Serialize>(res: Result<T, BridgeRpcError>) -> Response {
    match res {
        Ok(v) => json(
            200,
            &serde_json::to_value(v).unwrap_or(serde_json::Value::Null),
        ),
        Err(err) => bridge_error_response(&err),
    }
}

impl Admin {
    /// Builds an admin bridge without a live terminal bridge.
    pub fn new(
        artifacts: PathBuf,
        results: PathBuf,
        token: AdminToken,
        in_flight: Arc<InFlight>,
    ) -> Self {
        Self::build(artifacts, results, token, in_flight, None)
    }

    /// Builds an admin bridge with `/internal/v1/terminals*` wired to `bridge`.
    pub fn with_bridge(
        artifacts: PathBuf,
        results: PathBuf,
        token: AdminToken,
        in_flight: Arc<InFlight>,
        bridge: Arc<TerminalBridge>,
    ) -> Self {
        Self::build(artifacts, results, token, in_flight, Some(bridge))
    }

    fn build(
        artifacts: PathBuf,
        results: PathBuf,
        token: AdminToken,
        in_flight: Arc<InFlight>,
        bridge: Option<Arc<TerminalBridge>>,
    ) -> Self {
        Self {
            artifacts,
            results,
            token,
            in_flight,
            bridge,
            s3_offload: None,
            terminal_inflight: AtomicUsize::new(0),
            terminal_long_waits: AtomicUsize::new(0),
        }
    }

    /// Attaches an optional S3/R2/COS offload mirror client.
    #[must_use]
    pub fn with_s3_offload(mut self, s3_offload: Option<Arc<S3Offload>>) -> Self {
        self.s3_offload = s3_offload;
        self
    }

    fn authorized(&self, request: &Request<'_>) -> bool {
        request
            .header("Authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|p| self.token.matches(p.trim().as_bytes()))
    }

    /// Handles a standard HTTP admin request.
    pub fn handle(&self, request: &mut Request<'_>) -> Response {
        match self.handle_or_upgrade(request) {
            HandleOutcome::Response(response) => response,
            HandleOutcome::Upgrade(_) => error(400, "bad_request"),
        }
    }

    /// Handles one admin request, supporting `Upgrade: spawn-herdr-relay.v1` on attach.
    pub fn handle_or_upgrade(&self, request: &mut Request<'_>) -> HandleOutcome {
        if !self.authorized(request) {
            return HandleOutcome::Response(
                error(401, "unauthorized").header("WWW-Authenticate", "Bearer"),
            );
        }
        let len = match framing(request) {
            Ok(len) => len,
            Err(refused) => return HandleOutcome::Response(refused),
        };
        let (target, method) = (request.target.clone(), request.method.clone());
        if let Some(route) = parse_terminal_route(&target) {
            return self.handle_terminal_route(request, &method, len, &route);
        }
        HandleOutcome::Response(self.handle_artifact_or_result(&target, &method, len, request))
    }

    fn terminal_slot(&self) -> Result<SlotPermit<'_>, Response> {
        SlotPermit::try_acquire(&self.terminal_inflight, MAX_CONCURRENT_TERMINAL_CALLS)
            .ok_or_else(|| error(503, "terminal_busy"))
    }

    fn handle_terminal_route(
        &self,
        request: &mut Request<'_>,
        method: &str,
        len: Option<u64>,
        route: &TerminalAdminRoute<'_>,
    ) -> HandleOutcome {
        let Some(bridge) = self.bridge.as_ref() else {
            return HandleOutcome::Response(error(503, "terminal_bridge_unavailable"));
        };
        match *route {
            TerminalAdminRoute::List { scope } => HandleOutcome::Response(if method == "GET" {
                bodiless(len, || {
                    json(
                        200,
                        &serde_json::json!({ "terminals": bridge.list_terminals(scope) }),
                    )
                })
            } else {
                error(405, "method_not_allowed")
            }),
            TerminalAdminRoute::Snapshot { node, local, scope } => {
                HandleOutcome::Response(if method == "GET" {
                    bodiless(len, || match self.terminal_slot() {
                        Ok(_inflight) => bridge_result_response(bridge.snapshot(
                            node,
                            local,
                            scope,
                            Duration::from_secs(10),
                        )),
                        Err(resp) => resp,
                    })
                } else {
                    error(405, "method_not_allowed")
                })
            }
            TerminalAdminRoute::Rpc { node, local } => HandleOutcome::Response(
                self.handle_terminal_rpc(bridge, request, method, len, node, local)
                    .unwrap_or_else(|r| r),
            ),
            TerminalAdminRoute::Attach(attach) => {
                self.handle_terminal_attach(bridge, request, method, len, attach)
            }
        }
    }

    fn handle_terminal_rpc(
        &self,
        bridge: &TerminalBridge,
        request: &mut Request<'_>,
        method: &str,
        len: Option<u64>,
        node: &str,
        local: &str,
    ) -> Result<Response, Response> {
        if method != "POST" {
            return Err(error(405, "method_not_allowed"));
        }
        let n = len.ok_or_else(|| error(400, "content_length"))?;
        if n > MAX_BRIDGE_WS_PAYLOAD as u64 {
            return Err(error(413, "too_large"));
        }
        let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
        request
            .body()
            .read_exact(&mut buf)
            .map_err(|_| error(400, "truncated_body"))?;
        let body =
            proto_json::parse::<AdminRpcBody>(&buf).map_err(|_| error(400, "bad_rpc_body"))?;
        body.validate()
            .map_err(|_| error(400, "invalid_rpc_command"))?;
        let timeout = rpc_timeout(&body.command);
        let _inflight = self.terminal_slot()?;
        let _long_wait = (timeout > LONG_TERMINAL_WAIT_THRESHOLD)
            .then(|| {
                SlotPermit::try_acquire(
                    &self.terminal_long_waits,
                    MAX_CONCURRENT_LONG_TERMINAL_WAITS,
                )
                .ok_or_else(|| error(503, "terminal_busy"))
            })
            .transpose()?;
        Ok(bridge_result_response(bridge.rpc(
            node,
            local,
            body.scope,
            body.command,
            timeout,
        )))
    }

    fn handle_terminal_attach(
        &self,
        bridge: &Arc<TerminalBridge>,
        request: &Request<'_>,
        method: &str,
        len: Option<u64>,
        attach: AttachRequest<'_>,
    ) -> HandleOutcome {
        if method != "GET" {
            return HandleOutcome::Response(error(405, "method_not_allowed"));
        }
        if !matches!(len, None | Some(0)) {
            return HandleOutcome::Response(error(400, "unexpected_body"));
        }
        if !request.has_header_token("Connection", "upgrade")
            || !request.has_header_token("Upgrade", ADMIN_RELAY_SUBPROTOCOL)
        {
            return HandleOutcome::Response(error(400, "upgrade_required"));
        }
        let _inflight = match self.terminal_slot() {
            Ok(p) => p,
            Err(r) => return HandleOutcome::Response(r),
        };
        match bridge.prepare_attach(&attach) {
            Ok(pending) => {
                let resize_flag = if pending.resize_notifications {
                    "1"
                } else {
                    "0"
                };
                let bridge_ref = Arc::clone(bridge);
                HandleOutcome::Upgrade(UpgradeResponse {
                    headers: vec![
                        ("Connection".into(), "Upgrade".into()),
                        ("Upgrade".into(), ADMIN_RELAY_SUBPROTOCOL.into()),
                        ("X-Herdr-Resize-Notifications".into(), resize_flag.into()),
                        ("Cache-Control".into(), "no-store".into()),
                    ],
                    on_upgrade: Box::new(move |socket, leftover| {
                        bridge_ref.activate_attach(pending, socket, leftover);
                    }),
                })
            }
            Err(err) => HandleOutcome::Response(bridge_error_response(&err)),
        }
    }

    fn handle_artifact_or_result(
        &self,
        target: &str,
        method: &str,
        len: Option<u64>,
        request: &mut Request<'_>,
    ) -> Response {
        if let Some(address) = target.strip_prefix(ARTIFACTS) {
            let Ok(digest) = Digest::parse(address) else {
                return error(400, "bad_digest");
            };
            return match (method, len) {
                ("HEAD", _) => bodiless(len, || self.head_artifact(&digest).unwrap_or_else(|r| r)),
                ("PUT", Some(n)) => self.put_artifact(request, &digest, n).unwrap_or_else(|r| r),
                ("PUT", None) => error(400, "content_length"),
                _ => error(405, "method_not_allowed"),
            };
        }
        if target == MANIFEST {
            return match (method, len) {
                ("PUT", Some(n)) => self.put_manifest(request, n).unwrap_or_else(|r| r),
                ("PUT", None) => error(400, "content_length"),
                _ => error(405, "method_not_allowed"),
            };
        }
        if let Some(query) = results_query(target) {
            return match (method, Page::parse(query)) {
                ("GET", Ok(page)) => {
                    bodiless(len, || self.list_results(&page).unwrap_or_else(|r| r))
                }
                ("GET", Err(refused)) => error(400, refused),
                _ => error(405, "method_not_allowed"),
            };
        }
        if let Some(rest) = target.strip_prefix(RESULTS) {
            return match (method, rest.split_once('/')) {
                ("GET", Some((name, file))) => {
                    bodiless(len, || self.get_result(name, file).unwrap_or_else(|r| r))
                }
                ("DELETE", None) => {
                    bodiless(len, || self.delete_result(rest).unwrap_or_else(|r| r))
                }
                ("GET" | "DELETE", _) => error(400, "bad_result"),
                _ => error(405, "method_not_allowed"),
            };
        }
        error(404, "not_found")
    }

    fn root(&self) -> io::Result<OwnedFd> {
        open_root(&self.artifacts)
    }

    fn head_artifact(&self, digest: &Digest) -> Result<Response, Response> {
        let opened = self.root().and_then(|root| {
            let algo = open_dir(&root, digest.algo().name())?;
            let shard = open_dir(&algo, digest.shard())?;
            open_file_at(&shard, digest.hex(), OFlags::WRONLY)
        });
        let file = opened.map_err(|w| self.open_err("open", &w))?;
        let meta = file.metadata().map_err(|w| self.fault("stat", &w))?;
        if !meta.file_type().is_file() {
            return Err(error(404, "not_found"));
        }
        file.set_modified(SystemTime::now())
            .map_err(|w| self.fault("mtime", &w))?;
        Ok(Response::bytes(200, Vec::new()).header(HEADER_ARTIFACT_SIZE, meta.len().to_string()))
    }

    fn shard_dir(&self, digest: &Digest) -> io::Result<OwnedFd> {
        let root = self.root()?;
        let algo = make_dir(&root, digest.algo().name())?;
        make_dir(&algo, digest.shard())
    }

    fn scratch(&self, tag: &str) -> io::Result<(Scratch, File)> {
        let dir = make_dir(&self.root()?, SCRATCH_DIR)?;
        let name = scratch_name(tag);
        let file = File::from(rustix::fs::openat(
            &dir,
            name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH,
        )?);
        Ok((
            Scratch {
                dir,
                name,
                kept: false,
            },
            file,
        ))
    }

    fn put_artifact(
        &self,
        request: &mut Request<'_>,
        digest: &Digest,
        len: u64,
    ) -> Result<Response, Response> {
        if len > MAX_ARTIFACT {
            return Err(error(413, "too_large"));
        }
        let shard = self
            .shard_dir(digest)
            .map_err(|w| self.fault("shard", &w))?;
        let (scratch, file) = self
            .scratch("artifact")
            .map_err(|w| self.fault("scratch", &w))?;
        let got = stream(file, request.body(), len)
            .map_err(|w| self.fault("upload", &w))?
            .ok_or_else(|| error(400, "short_body"))?;
        if got != digest.hex() {
            return Err(error(400, "digest_mismatch"));
        }
        scratch
            .persist(&shard, digest.hex())
            .map_err(|w| self.fault("rename", &w))?;
        if let Some(s3) = &self.s3_offload {
            let local_path = artifacts::artifact_path(&self.artifacts, digest);
            if let Err(why) = s3.mirror_put(digest, &local_path, len) {
                eprintln!("spawn-node-gateway: s3 offload mirror failed for {digest}: {why}");
            }
        }
        Ok(json(
            200,
            &serde_json::json!({"ok": true, "digest": digest.to_string(), "size": len}),
        ))
    }

    fn put_manifest(&self, request: &mut Request<'_>, len: u64) -> Result<Response, Response> {
        if len > MAX_MANIFEST {
            return Err(error(413, "too_large"));
        }
        let (scratch, file) = self
            .scratch("manifest")
            .map_err(|w| self.fault("scratch", &w))?;
        stream(file, request.body(), len)
            .map_err(|w| self.fault("manifest", &w))?
            .ok_or_else(|| error(400, "short_body"))?;
        let bytes = scratch
            .read_back(MAX_MANIFEST)
            .map_err(|w| self.fault("manifest", &w))?;
        if let Err(refused) = artifacts::manifest_of(&bytes, 0, None) {
            let why = match refused {
                artifacts::ManifestError::Invalid(why) => why,
                artifacts::ManifestError::Missing => "not a regular file".to_string(),
            };
            return Err(json(
                400,
                &serde_json::json!({"error": "bad_manifest", "why": why}),
            ));
        }
        self.root()
            .and_then(|root| scratch.persist(&root, REGISTRY_MANIFEST))
            .map_err(|w| self.fault("manifest", &w))?;
        Ok(json(200, &serde_json::json!({"ok": true, "size": len})))
    }

    fn get_result(&self, name: &str, file: &str) -> Result<Response, Response> {
        if result_name(name).is_none() {
            return Err(error(400, "bad_result"));
        }
        if !RESULT_FILES.contains(&file) {
            return Err(error(400, "bad_result_file"));
        }
        let root = self.results_root().map_err(|w| self.fault("results", &w))?;
        let file = open_dir(&root, name)
            .and_then(|dir| open_file_at(&dir, file, OFlags::RDONLY))
            .map_err(|w| self.open_err("result", &w))?;
        let meta = file.metadata().map_err(|w| self.fault("result", &w))?;
        if !meta.file_type().is_file() {
            return Err(error(404, "not_found"));
        }
        Ok(Response {
            status: 200,
            headers: Vec::new(),
            body: Body::File {
                file,
                offset: 0,
                len: meta.len(),
            },
        }
        .header("Content-Type", "application/octet-stream"))
    }

    fn list_results(&self, page: &Page<'_>) -> Result<Response, Response> {
        let root = self.results_root().map_err(|w| self.fault("results", &w))?;
        let (names, next) = rustix::fs::Dir::read_from(&root)
            .and_then(|dir| {
                let mut names = Vec::new();
                for entry in dir {
                    let entry = entry?;
                    if let Ok(name) = entry.file_name().to_str()
                        && result_name(name).is_some()
                    {
                        names.push(name.to_string());
                    }
                }
                page.cut(names, |name| {
                    match rustix::fs::statat(&root, name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(stat) => {
                            Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
                        }
                        Err(errno) if errno == Errno::NOENT => Ok(false),
                        Err(errno) => Err(errno),
                    }
                })
            })
            .map_err(|errno| self.fault("results", &errno.into()))?;
        Ok(json(
            200,
            &serde_json::json!({ "results": names, "next_after": next }),
        ))
    }

    fn delete_result(&self, name: &str) -> Result<Response, Response> {
        if result_name(name).is_none() {
            return Err(error(400, "bad_result"));
        }
        let _claim = self
            .in_flight
            .claim(name)
            .ok_or_else(|| error(409, "upload_in_flight"))?;
        let root = self.results_root().map_err(|w| self.fault("results", &w))?;
        let stat = rustix::fs::statat(&root, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|e| {
            if e == Errno::NOENT {
                error(404, "not_found")
            } else {
                self.fault("delete", &e.into())
            }
        })?;
        let removed = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            CString::new(name)
                .map_err(io::Error::other)
                .and_then(|n| remove_tree_at(&root, &n))
        } else {
            gone_ok(rustix::fs::unlinkat(&root, name, AtFlags::empty()))
        };
        removed.map_err(|w| self.fault("delete", &w))?;
        Ok(json(200, &serde_json::json!({"ok": true})))
    }

    fn open_err(&self, what: &str, why: &io::Error) -> Response {
        if absent(why) {
            error(404, "not_found")
        } else {
            self.fault(what, why)
        }
    }

    fn results_root(&self) -> io::Result<OwnedFd> {
        Ok(rustix::fs::openat(
            CWD,
            self.results.as_path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    }

    fn fault(&self, what: &str, why: &io::Error) -> Response {
        eprintln!(
            "spawn-node-gateway: admin: {what} under {}: {why}",
            self.artifacts.display()
        );
        error(503, "io")
    }
}

fn gone_ok(unlinked: rustix::io::Result<()>) -> io::Result<()> {
    match unlinked {
        Err(errno) if errno == Errno::NOENT => Ok(()),
        other => other.map_err(io::Error::from),
    }
}

fn remove_tree_at(at: &OwnedFd, name: &CStr) -> io::Result<()> {
    let dir = match open_dir(at, name) {
        Ok(dir) => dir,
        Err(why) if why.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(why) => return Err(why),
    };
    let mut names = Vec::new();
    for entry in rustix::fs::Dir::read_from(&dir)? {
        let entry = entry?;
        let child = entry.file_name();
        if child.to_bytes() != b"." && child.to_bytes() != b".." {
            names.push(child.to_owned());
        }
    }
    for child in &names {
        let stat = match rustix::fs::statat(&dir, child.as_c_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(errno) if errno == Errno::NOENT => continue,
            Err(errno) => return Err(errno.into()),
        };
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            remove_tree_at(&dir, child)?;
        } else {
            gone_ok(rustix::fs::unlinkat(
                &dir,
                child.as_c_str(),
                AtFlags::empty(),
            ))?;
        }
    }
    gone_ok(rustix::fs::unlinkat(at, name, AtFlags::REMOVEDIR))
}

fn stream(mut file: File, body: &mut impl io::Read, len: u64) -> io::Result<Option<String>> {
    let mut hasher = Sha256::new();
    let mut limited = body.take(len);
    let mut buffer = vec![0_u8; 256 * 1024];
    let mut total = 0_u64;
    loop {
        let read = match limited.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(why) if why.kind() == io::ErrorKind::Interrupted => continue,
            Err(why)
                if matches!(
                    why.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(None);
            }
            Err(why) => return Err(why),
        };
        total += read as u64;
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
    }
    if total != len {
        return Ok(None);
    }
    file.sync_all()?;
    Ok(Some(hex(&hasher.finalize())))
}

struct Worker(Arc<Admin>);

impl http::Handler for Worker {
    fn handle(&mut self, request: &mut Request<'_>) -> Response {
        self.0.handle(request)
    }

    fn handle_or_upgrade(&mut self, request: &mut Request<'_>) -> HandleOutcome {
        self.0.handle_or_upgrade(request)
    }

    fn malformed(&mut self, _peer: IpAddr) -> Response {
        error(400, "bad_request")
    }
}

#[derive(Debug)]
enum TerminalAdminRoute<'a> {
    List {
        scope: BridgeScope,
    },
    Snapshot {
        node: &'a str,
        local: &'a str,
        scope: BridgeScope,
    },
    Rpc {
        node: &'a str,
        local: &'a str,
    },
    Attach(AttachRequest<'a>),
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .find_map(|p| p.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
}

fn parse_scope_query(query: &str) -> Result<BridgeScope, ()> {
    match query_param(query, "scope") {
        None | Some("spawn_managed_only") => Ok(BridgeScope::SpawnManagedOnly),
        Some("all") => Ok(BridgeScope::All),
        Some(_) => Err(()),
    }
}

fn parse_terminal_route(target: &str) -> Option<TerminalAdminRoute<'_>> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path == TERMINALS_LIST {
        return Some(TerminalAdminRoute::List {
            scope: parse_scope_query(query).ok()?,
        });
    }
    let rest = path.strip_prefix(TERMINALS_PREFIX)?;
    let (node, after_node) = rest.split_once('/')?;
    let (local, action) = after_node.split_once('/')?;
    if !is_safe_node_name(node) {
        return None;
    }
    if action == "rpc" && query.is_empty() {
        return (is_safe_local_terminal(local) || local == GUARDIAN_RPC_LOCAL)
            .then_some(TerminalAdminRoute::Rpc { node, local });
    }
    if !is_safe_local_terminal(local) {
        return None;
    }
    match action {
        "snapshot" => Some(TerminalAdminRoute::Snapshot {
            node,
            local,
            scope: parse_scope_query(query).ok()?,
        }),
        "attach" => {
            let scope = parse_scope_query(query).ok()?;
            let cols = query_param(query, "cols")
                .and_then(|v| parse_decimal(v).ok())
                .and_then(|n| u16::try_from(n.clamp(1, 512)).ok())
                .unwrap_or(80);
            let rows = query_param(query, "rows")
                .and_then(|v| parse_decimal(v).ok())
                .and_then(|n| u16::try_from(n.clamp(1, 256)).ok())
                .unwrap_or(24);
            let mode = match query_param(query, "mode") {
                None => BridgeAttachMode::Observe,
                Some(v) => BridgeAttachMode::parse(v)?,
            };
            Some(TerminalAdminRoute::Attach(AttachRequest {
                node_name: node,
                local,
                scope,
                cols,
                rows,
                mode,
                timeout: Duration::from_secs(10),
            }))
        }
        _ => None,
    }
}

fn bridge_error_response(err: &BridgeRpcError) -> Response {
    let status = if (400..=599).contains(&err.status) {
        err.status
    } else {
        502
    };
    json(
        status,
        &serde_json::json!({ "error": err.message, "kind": err.kind }),
    )
}

fn rpc_timeout(command: &BridgeRpcCommand) -> Duration {
    let wait_ms = match command {
        BridgeRpcCommand::Send {
            wait_timeout_ms: Some(ms),
            ..
        } => *ms,
        BridgeRpcCommand::Interrupt { timeout_ms } => timeout_ms.unwrap_or(10_000),
        BridgeRpcCommand::Wait { timeout_ms, .. } => *timeout_ms,
        BridgeRpcCommand::EnsureGuardian {} => return Duration::from_secs(15),
        _ => return Duration::from_secs(10),
    };
    Duration::from_millis(wait_ms.min(120_000)).saturating_add(Duration::from_secs(5))
}

/// Connection deadlines for the loopback admin bridge (slower floor for SSH tunnels).
pub const ADMIN_TIMEOUTS: http::Timeouts = http::Timeouts {
    idle: Duration::from_secs(65),
    head: Duration::from_secs(10),
    body_base: Duration::from_mins(1),
    body_min_rate: 32 * 1024,
    drain_bytes: 4 * 1024 * 1024,
    drain_time: Duration::from_secs(2),
};

/// Serves the admin bridge on a loopback `listener`.
pub fn spawn(listener: TcpListener, admin: &Arc<Admin>) -> io::Result<http::Server> {
    spawn_with(listener, admin, ADMIN_TIMEOUTS)
}

/// [`spawn`] with custom connection timeouts.
pub fn spawn_with(
    listener: TcpListener,
    admin: &Arc<Admin>,
    timeouts: http::Timeouts,
) -> io::Result<http::Server> {
    let local = listener.local_addr()?;
    if !local.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the admin bridge listens on loopback only, not {local}"),
        ));
    }
    http::spawn_cutting_early(listener, WORKERS, timeouts, http::DRAIN_HEADROOM, || {
        Worker(Arc::clone(admin))
    })
}

/// True when `target` names an `/internal` admin route.
pub fn is_internal(target: &str) -> bool {
    target.starts_with(PREFIX) || target == PREFIX.trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_timeouts_match_documented_loopback_limits() {
        assert_eq!(ADMIN_TIMEOUTS.idle, Duration::from_secs(65));
        assert_eq!(ADMIN_TIMEOUTS.head, Duration::from_secs(10));
        assert_eq!(ADMIN_TIMEOUTS.body_base, Duration::from_mins(1));
        assert_eq!(ADMIN_TIMEOUTS.body_min_rate, 32 * 1024);
        assert_eq!(ADMIN_TIMEOUTS.drain_bytes, 4 * 1024 * 1024);
        assert_eq!(ADMIN_TIMEOUTS.drain_time, Duration::from_secs(2));
    }

    #[test]
    fn admin_worker_count_is_pinned() {
        assert_eq!(WORKERS, 16);
    }

    fn bridge_error(status: u16, kind: &str, message: &str) -> BridgeRpcError {
        BridgeRpcError {
            status,
            kind: kind.to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn bridge_error_response_pins_envelope_and_passthrough_status() {
        // Stable (status, kind, message) triples documented in
        // docs/node-protocol-v1.md §2.4 for the terminal-bridge relay routes.
        let triples: [(u16, &str, &str); 6] = [
            (503, "unavailable", "node demo bridge session closed"),
            (503, "unavailable", "node bridge is draining"),
            (
                503,
                "unavailable",
                "node demo is not connected to terminal bridge",
            ),
            (503, "busy", "bridge request waiter capacity exceeded"),
            (503, "busy", "max concurrent streams exceeded"),
            (503, "runtime_unavailable", "runtime ledger unavailable"),
        ];

        for (status, kind, message) in triples {
            let response = bridge_error_response(&bridge_error(status, kind, message));
            assert_eq!(response.status, status, "status for {message}");
            assert_eq!(
                response.header_value("Content-Type"),
                Some("application/json")
            );
            let Body::Bytes(bytes) = &response.body else {
                panic!("bridge error response must be an in-memory body");
            };
            let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(
                parsed,
                serde_json::json!({ "error": message, "kind": kind }),
                "parsed envelope for {message}"
            );
            // Compact wire encoding, with `error` emitted before `kind`.
            assert_eq!(
                String::from_utf8(bytes.clone()).unwrap(),
                format!("{{\"error\":\"{message}\",\"kind\":\"{kind}\"}}")
            );
        }
    }

    #[test]
    fn bridge_error_response_normalizes_out_of_range_status_to_502() {
        for status in [0, 200, 399, 600, 700] {
            let response = bridge_error_response(&bridge_error(
                status,
                "unavailable",
                "node bridge is draining",
            ));
            assert_eq!(response.status, 502, "status {status} must map to 502");
        }

        for status in [400, 404, 409, 503, 599] {
            let response = bridge_error_response(&bridge_error(
                status,
                "busy",
                "bridge request waiter capacity exceeded",
            ));
            assert_eq!(response.status, status, "status {status} must pass through");
        }
    }

    #[test]
    fn runtime_refused_triple_bridges_as_403_envelope() {
        // The runtime ledger SQL-failure arm returns the documented
        // (403, "runtime_refused", ...) triple; `bridge_error_response` wraps
        // it in the unsigned `{error, kind}` envelope.
        let response = bridge_error_response(&bridge_error(
            403,
            "runtime_refused",
            "invalid runtime operation or stale lease",
        ));
        assert_eq!(response.status, 403);
        assert_eq!(
            response.header_value("Content-Type"),
            Some("application/json")
        );
        let Body::Bytes(bytes) = &response.body else {
            panic!("bridge error response must be an in-memory body");
        };
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            r#"{"error":"invalid runtime operation or stale lease","kind":"runtime_refused"}"#
        );
        let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "error": "invalid runtime operation or stale lease",
                "kind": "runtime_refused",
            })
        );
        assert!(
            response
                .header_value("X-Spawn-Unavailable-Reason")
                .is_none()
        );
        assert_eq!(response.headers.len(), 1);
    }

    fn assert_unsigned_json_503(response: &Response, word: &str) {
        assert_eq!(response.status, 503, "status for {word}");
        assert_eq!(
            response.header_value("Content-Type"),
            Some("application/json"),
            "content type for {word}"
        );
        let Body::Bytes(bytes) = &response.body else {
            panic!("{word}: error response must be an in-memory body");
        };
        assert_eq!(
            bytes,
            format!(r#"{{"error":"{word}"}}"#).as_bytes(),
            "exact compact body bytes for {word}"
        );
        let parsed: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(parsed, serde_json::json!({ "error": word }));

        // The plain admin listener errors carry neither the diagnostic
        // unavailable-reason header nor node signature headers.
        assert!(
            response
                .header_value("X-Spawn-Unavailable-Reason")
                .is_none(),
            "{word} must not carry X-Spawn-Unavailable-Reason"
        );
        assert!(response.header_value("Spawn-Primary-Key").is_none());
        assert!(response.header_value("Spawn-Primary-Sig").is_none());
        assert!(
            !response.headers.iter().any(|(name, _)| {
                let lower = name.to_ascii_lowercase();
                lower.starts_with("spawn-") || lower.starts_with("x-spawn-")
            }),
            "{word} must not carry any Spawn-* header: {:?}",
            response.headers
        );
        // `error()` -> `json()` attaches exactly the Content-Type header.
        assert_eq!(
            response.headers.len(),
            1,
            "{word} headers: {:?}",
            response.headers
        );
    }

    #[test]
    fn plain_admin_503_error_bodies_are_unsigned_json() {
        for word in ["terminal_busy", "terminal_bridge_unavailable", "io"] {
            assert_unsigned_json_503(&error(503, word), word);
        }
    }

    fn admin_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-node-gateway-admin-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_admin(tag: &str) -> (PathBuf, Admin) {
        let dir = admin_test_dir(tag);
        let token = AdminToken::new("test-admin-token-0123456789").unwrap();
        let admin = Admin::new(
            dir.clone(),
            dir.join("results"),
            token,
            Arc::new(InFlight::default()),
        );
        (dir, admin)
    }

    #[test]
    fn terminal_slot_exhaustion_emits_terminal_busy() {
        // Drives the shared `terminal_slot()` call site used by snapshot,
        // attach, and the first RPC acquisition.
        let (dir, admin) = test_admin("slot-busy");
        let mut held = Vec::new();
        while let Some(permit) =
            SlotPermit::try_acquire(&admin.terminal_inflight, MAX_CONCURRENT_TERMINAL_CALLS)
        {
            held.push(permit);
        }
        assert_eq!(held.len(), MAX_CONCURRENT_TERMINAL_CALLS);

        let response = match admin.terminal_slot() {
            Err(response) => response,
            Ok(_permit) => panic!("exhausted terminal slots must refuse"),
        };
        assert_unsigned_json_503(&response, "terminal_busy");

        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fault_emits_io_503_without_diagnostic_headers() {
        // Drives the real `Admin::fault` arm used by artifact/result fs faults.
        let (dir, admin) = test_admin("fault-io");
        let response = admin.fault("delete", &io::Error::other("simulated fs failure"));
        assert_unsigned_json_503(&response, "io");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn admin_request(method: &str, target: &str, token: &str, body: Option<&[u8]>) -> Vec<u8> {
        let mut request = format!(
            "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n"
        );
        if let Some(body) = body {
            use std::fmt::Write as _;
            write!(&mut request, "Content-Length: {}\r\n", body.len()).unwrap();
        }
        request.push_str("\r\n");
        let mut bytes = request.into_bytes();
        if let Some(body) = body {
            bytes.extend_from_slice(body);
        }
        bytes
    }

    fn http_exchange(
        addr: std::net::SocketAddr,
        request: &[u8],
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        use std::io::BufRead;
        use std::net::TcpStream;

        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(request).unwrap();

        let mut reader = std::io::BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).unwrap();
        let status = status_line
            .split_whitespace()
            .nth(1)
            .expect("HTTP status line")
            .parse()
            .unwrap();

        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').expect("header line");
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }

        let length = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).unwrap();
        (status, headers, body)
    }

    fn wire_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn assert_no_spawn_wire_headers(headers: &[(String, String)]) {
        assert!(
            !headers
                .iter()
                .any(|(name, _)| name.starts_with("spawn-") || name.starts_with("x-spawn-")),
            "admin 503 must not carry Spawn-* headers: {headers:?}"
        );
    }

    fn spawn_test_admin(admin: &Arc<Admin>) -> (std::net::SocketAddr, http::Server) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = spawn(listener, admin).unwrap();
        (addr, server)
    }

    #[test]
    fn terminal_routes_return_the_unsigned_503_bodies_over_http() {
        const TOKEN: &str = "test-admin-token-0123456789";

        // Bridge not wired: the bridge-presence guard answers before slots.
        {
            let dir = admin_test_dir("http-no-bridge");
            let admin = Arc::new(Admin::new(
                dir.clone(),
                dir.join("results"),
                AdminToken::new(TOKEN).unwrap(),
                Arc::new(InFlight::default()),
            ));
            let (addr, server) = spawn_test_admin(&admin);
            let request = admin_request("GET", "/internal/v1/terminals?scope=all", TOKEN, None);
            let (status, headers, body) = http_exchange(addr, &request);
            assert_eq!(status, 503);
            assert_eq!(body, br#"{"error":"terminal_bridge_unavailable"}"#);
            assert_eq!(
                wire_header(&headers, "content-type"),
                Some("application/json")
            );
            assert!(wire_header(&headers, "x-spawn-unavailable-reason").is_none());
            assert_no_spawn_wire_headers(&headers);
            let _ = server.drain(Duration::from_secs(2));
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Snapshot route with every terminal slot held: the shared
        // `terminal_slot()` refusal at the snapshot call site.
        {
            let dir = admin_test_dir("http-snapshot-busy");
            let bridge = Arc::new(TerminalBridge::new());
            let admin = Arc::new(Admin::with_bridge(
                dir.clone(),
                dir.join("results"),
                AdminToken::new(TOKEN).unwrap(),
                Arc::new(InFlight::default()),
                bridge,
            ));
            let mut held = Vec::new();
            while let Some(permit) =
                SlotPermit::try_acquire(&admin.terminal_inflight, MAX_CONCURRENT_TERMINAL_CALLS)
            {
                held.push(permit);
            }
            assert_eq!(held.len(), MAX_CONCURRENT_TERMINAL_CALLS);

            let (addr, server) = spawn_test_admin(&admin);
            let request = admin_request(
                "GET",
                "/internal/v1/terminals/node1/t1/snapshot",
                TOKEN,
                None,
            );
            let (status, headers, body) = http_exchange(addr, &request);
            assert_eq!(status, 503);
            assert_eq!(body, br#"{"error":"terminal_busy"}"#);
            assert_eq!(
                wire_header(&headers, "content-type"),
                Some("application/json")
            );
            assert!(wire_header(&headers, "x-spawn-unavailable-reason").is_none());
            assert_no_spawn_wire_headers(&headers);

            drop(held);
            let _ = server.drain(Duration::from_secs(2));
            let _ = std::fs::remove_dir_all(&dir);
        }

        // RPC long-wait cap exhausted: the second `terminal_busy` call site
        // in `handle_terminal_rpc`, reached only after a valid long-wait body.
        {
            let dir = admin_test_dir("http-rpc-long-wait-busy");
            let bridge = Arc::new(TerminalBridge::new());
            let admin = Arc::new(Admin::with_bridge(
                dir.clone(),
                dir.join("results"),
                AdminToken::new(TOKEN).unwrap(),
                Arc::new(InFlight::default()),
                bridge,
            ));
            let mut held_long = Vec::new();
            while let Some(permit) = SlotPermit::try_acquire(
                &admin.terminal_long_waits,
                MAX_CONCURRENT_LONG_TERMINAL_WAITS,
            ) {
                held_long.push(permit);
            }
            assert_eq!(held_long.len(), MAX_CONCURRENT_LONG_TERMINAL_WAITS);

            let rpc_body = br#"{"scope":"all","command":{"method":"terminal.wait","after_turn":1,"timeout_ms":20000}}"#;
            let (addr, server) = spawn_test_admin(&admin);
            let request = admin_request(
                "POST",
                "/internal/v1/terminals/node1/t1/rpc",
                TOKEN,
                Some(rpc_body),
            );
            let (status, headers, body) = http_exchange(addr, &request);
            assert_eq!(status, 503);
            assert_eq!(body, br#"{"error":"terminal_busy"}"#);
            assert_eq!(
                wire_header(&headers, "content-type"),
                Some("application/json")
            );
            assert!(wire_header(&headers, "x-spawn-unavailable-reason").is_none());
            assert_no_spawn_wire_headers(&headers);

            drop(held_long);
            let _ = server.drain(Duration::from_secs(2));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
