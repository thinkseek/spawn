//! The loopback admin bridge: how the integrator on another host (the
//! control plane) writes the artifacts this gateway serves and reads back
//! the results it stores, without sharing a filesystem with it.
//!
//! Served on its own listener (`SPAWN_NODE_GATEWAY_ADMIN_LISTEN`, loopback
//! only: [`crate::config`] refuses any other address and [`spawn`] checks
//! the bound one again), never on the nodes' listener, which answers every
//! `/internal/` target `404`. Every request carries `Authorization: Bearer
//! <token>`, the token of `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE`, compared in
//! constant time; anything else is `401` before the target is even read.
//!
//! | route | answer |
//! | --- | --- |
//! | `HEAD /internal/v1/artifacts/<algo:hex>` | `200` (mtime refreshed, `Spawn-Artifact-Size`) or `404` |
//! | `PUT /internal/v1/artifacts/<algo:hex>` | streamed to `<artifacts>/.tmp/`, hashed, renamed into place: `200`; `400` on a digest mismatch |
//! | `PUT /internal/v1/registry-manifest` | checked as `GET /node/v1/registry-manifest` checks it, written atomically: `200` |
//! | `GET /internal/v1/results[?after=<name>&limit=<n>]` | `{"results":[…],"next_after":…}`: the stored results' names (`<job>.<epoch>`, sorted), each a directory under the spool, none followed; those after `after` (a result's name, else `400`), at most `limit` (1 to 1000, 1000 by default, else `400`); `next_after` the page's last name while more follow, else `null` |
//! | `GET /internal/v1/results/<job>.<epoch>/<file>` | `meta.json`, `log`, `verdict` or `bundle`: the bytes, or `404` |
//! | `DELETE /internal/v1/results/<job>.<epoch>` | the result's directory removed: `200`; `404` when absent; `409` while a node uploads it |
//!
//! Framing is checked on every route before anything else is done: no
//! `Transfer-Encoding`, at most one canonical `Content-Length`, a body only
//! on a `PUT` (which must have one). A `PUT` with `Expect: 100-continue` is
//! told `100 Continue` only once every check its head allows has passed
//! (the token, the framing, the size, the route, a scratch file); a refusal
//! comes instead, at once, and no body is waited for. A body still
//! streaming when a drain's cut-off comes is abandoned and its scratch file
//! removed ([`crate::http`]); one a crash left behind is swept at the next
//! start ([`sweep_scratch`]). Files are opened without following a symlink.
//! Answers are small JSON objects (`{"ok":true,…}` or `{"error":"…"}`), or a
//! result file's bytes; a `HEAD` answer carries no body.

use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, TcpListener};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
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
    BridgeScope, MAX_BRIDGE_WS_PAYLOAD, is_safe_local_terminal, is_safe_node_name,
};
use spawn_node_proto::{is_job_id, json as proto_json};

use crate::artifacts::{self, MAX_MANIFEST, REGISTRY_MANIFEST};
use crate::http::{self, Body, HandleOutcome, Request, Response, UpgradeResponse};
use crate::results::{self, InFlight};
use crate::s3_offload::S3Offload;
use crate::terminal_bridge::TerminalBridge;

/// Every admin route starts with this.
pub const PREFIX: &str = "/internal/";
const ARTIFACTS: &str = "/internal/v1/artifacts/";
const MANIFEST: &str = "/internal/v1/registry-manifest";
const RESULTS: &str = "/internal/v1/results/";
/// The listing of the stored results: an integrator removes the ones it
/// settled whatever its own ledger kept of them.
const RESULTS_LIST: &str = "/internal/v1/results";
const TERMINALS_LIST: &str = "/internal/v1/terminals";
const TERMINALS_PREFIX: &str = "/internal/v1/terminals/";
/// The most names one page of the results' listing holds, and how many it
/// holds when the request names no `limit`.
pub const RESULTS_PAGE: usize = 1000;
/// The response header carrying an artifact's size on a `HEAD` hit.
pub const HEADER_ARTIFACT_SIZE: &str = "Spawn-Artifact-Size";
/// The largest artifact taken: a baseline bundle or a cargo registry pack.
pub const MAX_ARTIFACT: u64 = 16 * 1024 * 1024 * 1024;
/// The fewest bytes a token may have.
pub const MIN_TOKEN: usize = 16;
/// The most bytes a token file may hold.
pub const MAX_TOKEN_FILE: u64 = 4096;
/// The result files the bridge reads back.
pub const RESULT_FILES: [&str; 4] = [results::META, results::LOG, "verdict", results::BUNDLE];
/// Worker threads of the admin listener: artifact/result ops plus bounded concurrent terminal calls.
pub const WORKERS: usize = 16;
/// Maximum concurrent blocking terminal RPC, snapshot, and attach handshakes on the admin listener.
pub const MAX_CONCURRENT_TERMINAL_CALLS: usize = 8;
/// Maximum concurrent long-running terminal waits/sends exceeding [`LONG_TERMINAL_WAIT_THRESHOLD`].
pub const MAX_CONCURRENT_LONG_TERMINAL_WAITS: usize = 4;
const LONG_TERMINAL_WAIT_THRESHOLD: Duration = Duration::from_secs(15);
/// The name every scratch file of the bridge starts with (under
/// `<artifacts>/.tmp/`), so a start sweeps only its own (the lock,
/// `<artifacts>/.admin.lock`, is never in `.tmp`).
const SCRATCH_PREFIX: &str = ".admin-";

/// `O_NOFOLLOW` (and `O_NONBLOCK`: a FIFO planted in place never blocks an
/// open) as `OpenOptionsExt::custom_flags` takes them.
fn no_follow() -> i32 {
    (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed()
}

/// Whether an open failed because nothing usable is at the path: missing,
/// a symlink (`O_NOFOLLOW`), a directory, or a parent that is not one.
fn absent(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || Errno::from_io_error(error).is_some_and(|errno| {
            [Errno::NOENT, Errno::LOOP, Errno::ISDIR, Errno::NOTDIR].contains(&errno)
        })
}

/// The bridge's bearer token, kept only as its SHA-256 (never printed).
#[derive(Clone, PartialEq, Eq)]
pub struct AdminToken([u8; 32]);

impl std::fmt::Debug for AdminToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AdminToken(<hidden>)")
    }
}

impl AdminToken {
    /// A token of at least [`MIN_TOKEN`] visible ASCII bytes. Errors never
    /// hold the token.
    pub fn new(secret: &str) -> Result<Self, String> {
        if secret.len() < MIN_TOKEN {
            return Err(format!("the admin token is shorter than {MIN_TOKEN} bytes"));
        }
        if !secret.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("the admin token holds a byte that is not visible ASCII".to_string());
        }
        Ok(Self(Sha256::digest(secret.as_bytes()).into()))
    }

    /// The token of `path`, read from one descriptor: opened without
    /// following a symlink, a regular file of mode exactly 0400 or 0600 (no
    /// setuid, setgid or sticky bit), at
    /// most [`MAX_TOKEN_FILE`] bytes, its trimmed content at least
    /// [`MIN_TOKEN`] visible ASCII bytes.
    pub fn load(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(no_follow())
            .open(path)
            .map_err(|error| format!("admin token file {shown}: {error}"))?;
        let meta = file
            .metadata()
            .map_err(|error| format!("admin token file {shown}: {error}"))?;
        if !meta.file_type().is_file() {
            return Err(format!("admin token file {shown} must be a regular file"));
        }
        // Setuid, setgid and sticky bits count too: exactly 0400 or 0600.
        let mode = meta.permissions().mode() & 0o7777;
        if mode != 0o400 && mode != 0o600 {
            return Err(format!(
                "admin token file {shown} has mode {mode:o}: must be 0400 or 0600"
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_TOKEN_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("admin token file {shown}: {error}"))?;
        if bytes.len() as u64 > MAX_TOKEN_FILE {
            return Err(format!(
                "admin token file {shown} is over {MAX_TOKEN_FILE} bytes"
            ));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("admin token file {shown} is not UTF-8"))?;
        Self::new(text.trim()).map_err(|why| format!("admin token file {shown}: {why}"))
    }

    /// Whether `presented` is the token: both hashed, the digests compared
    /// without an early exit (no timing tells how much of a guess matched,
    /// nor its length).
    pub fn matches(&self, presented: &[u8]) -> bool {
        let presented: [u8; 32] = Sha256::digest(presented).into();
        let differ = self
            .0
            .iter()
            .zip(presented.iter())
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

/// The bridge over the gateway's two directories.
#[derive(Debug)]
pub struct Admin {
    artifacts: PathBuf,
    results: PathBuf,
    token: AdminToken,
    /// The gateway's own: the results nodes are uploading right now.
    in_flight: Arc<InFlight>,
    /// Persistent outbound node terminal bridge, if wired.
    bridge: Option<Arc<TerminalBridge>>,
    /// Opt-in S3/R2/COS artifact offload mirror client.
    s3_offload: Option<Arc<S3Offload>>,
    terminal_inflight: AtomicUsize,
    terminal_long_waits: AtomicUsize,
}

/// A scratch name, never reused by this process.
fn scratch_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!(
        "{SCRATCH_PREFIX}{tag}-{}-{}-{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A scratch file in `<artifacts>/.tmp` (reached by `openat` from the
/// root, never through a symlink), removed when dropped unless
/// [`Scratch::persist`]ed.
struct Scratch {
    /// The scratch directory, opened.
    dir: OwnedFd,
    /// Its name there.
    name: String,
    kept: bool,
}

impl Scratch {
    /// Renamed to `name` in the directory `dir` (atomically, same
    /// filesystem), then `dir` synced so the rename survives a crash.
    /// The file read back whole (at most `most` bytes, and one more to
    /// tell it was over), opened by `openat` on the scratch directory's
    /// descriptor (never by its path), not following a symlink and a
    /// regular file.
    fn read_back(&self, most: u64) -> io::Result<Vec<u8>> {
        let file = File::from(rustix::fs::openat(
            &self.dir,
            self.name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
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

/// The directory `name` under `at`, opened without following a symlink
/// (`ELOOP`/`ENOTDIR` when it is one).
fn open_dir(at: impl AsFd, name: impl rustix::path::Arg) -> io::Result<OwnedFd> {
    Ok(rustix::fs::openat(
        at,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// The directory `name` under `at`, made when missing, then `at` synced
/// whether this call made it or found it (a concurrent maker's entry, or
/// one an interrupted sync left, is durable before anything is placed in
/// it), then opened without following a symlink.
fn make_dir(at: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
    match rustix::fs::mkdirat(at, name, mode) {
        Ok(()) => {}
        Err(errno) if errno == Errno::EXIST => {}
        Err(errno) => return Err(errno.into()),
    }
    rustix::fs::fsync(at)?;
    open_dir(at, name)
}

/// Whether `path` names its directory itself: not empty, no `.` or `..`
/// component and no trailing `/` (each of which would make the last
/// component opened something other than the directory named, and walk a
/// symlink `O_NOFOLLOW` is meant to refuse: `artifacts-link/.`).
pub fn plain_dir(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = path.as_os_str().as_bytes();
    !bytes.is_empty()
        && !bytes.ends_with(b"/")
        && bytes
            .split(|&b| b == b'/')
            .all(|segment| segment != b"." && segment != b"..")
}

/// The artifacts' root `artifacts`, opened as a directory that is not
/// itself a symlink (its parents are the configuration's, followed); a
/// path that does not name it itself ([`plain_dir`]) is refused.
fn open_root(artifacts: &Path) -> io::Result<OwnedFd> {
    plain_root(artifacts)?;
    open_dir(CWD, artifacts)
}

/// [`plain_dir`] of the artifacts' root, as an error.
fn plain_root(artifacts: &Path) -> io::Result<()> {
    if plain_dir(artifacts) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the artifacts' directory has a `.` or `..` component or a trailing /",
        ))
    }
}

/// The scratch directory's name under the artifacts' root.
const SCRATCH_DIR: &str = ".tmp";

/// Holds `<artifacts>/.admin.lock` (an exclusive `flock`) while it lives:
/// one gateway's bridge owns the scratch directory, and only it sweeps it.
/// The lock lives beside `.tmp`, never in it, so nothing that cleans the
/// scratch directory (`spawn gc`) can remove it.
#[derive(Debug)]
pub struct ScratchLock {
    held: File,
}

impl Drop for ScratchLock {
    fn drop(&mut self) {
        // Explicit `LOCK_UN` releases the open-file-description `flock`
        // immediately across any concurrent `fork` -> `execve` CLOEXEC window.
        let _ = self.held.unlock();
    }
}

/// The lock file's name under `<artifacts>`.
const LOCK_NAME: &str = ".admin.lock";

/// The scratch directory claimed: the artifacts' root and `.tmp` opened
/// without following a symlink (either one a symlink is refused), the
/// lock taken (refused at once, nothing touched, while another gateway's
/// bridge holds it), then what a crash left of the bridge's scratch files
/// swept. The lock, held for the bridge's life, and how many files went.
pub fn claim_scratch(artifacts: &Path) -> io::Result<(ScratchLock, usize)> {
    // Before anything is made: a path through `.` or `..` makes nothing.
    plain_root(artifacts)?;
    std::fs::create_dir_all(artifacts)?;
    let root = open_root(artifacts)?;
    let tmp = make_dir(&root, SCRATCH_DIR)?;
    let file = File::from(rustix::fs::openat(
        &root,
        LOCK_NAME,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}/{LOCK_NAME} is not a regular file", artifacts.display()),
        ));
    }
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "{}/{LOCK_NAME} is held by another gateway's admin bridge",
                    artifacts.display()
                ),
            ));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    let swept = sweep_scratch(&tmp)?;
    Ok((ScratchLock { held: file }, swept))
}

/// Remove what a crash left of the bridge's scratch files (its own regular
/// files, by name) in the scratch directory `tmp`: how many went. Only
/// under the lock ([`claim_scratch`]).
fn sweep_scratch(tmp: &OwnedFd) -> io::Result<usize> {
    let mut removed = 0;
    for entry in rustix::fs::Dir::read_from(tmp)? {
        let entry = entry?;
        let ours = entry
            .file_name()
            .to_str()
            .is_ok_and(|name| name.starts_with(SCRATCH_PREFIX));
        if !ours {
            continue;
        }
        let stat = rustix::fs::statat(tmp, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
            rustix::fs::unlinkat(tmp, entry.file_name(), AtFlags::empty())?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn json(status: u16, value: &serde_json::Value) -> Response {
    Response::bytes(status, value.to_string().into_bytes())
        .header("Content-Type", "application/json")
}

fn error(status: u16, word: &str) -> Response {
    json(status, &serde_json::json!({ "error": word }))
}

/// A request's framing: its one canonical `Content-Length` (None without
/// one), or the `400` of an ambiguous one (`Transfer-Encoding`, repeats).
fn framing(request: &Request<'_>) -> Result<Option<u64>, Response> {
    if request.header_count("Transfer-Encoding") > 0 {
        return Err(error(400, "transfer_encoding"));
    }
    match request.header_count("Content-Length") {
        0 => Ok(None),
        1 => request
            .header("Content-Length")
            .and_then(|value| parse_decimal(value).ok())
            .map(Some)
            .ok_or_else(|| error(400, "content_length")),
        _ => Err(error(400, "content_length")),
    }
}

/// The query of a results' listing target: empty for the bare route,
/// what follows `?` otherwise; `None` for any other target.
fn results_query(target: &str) -> Option<&str> {
    let rest = target.strip_prefix(RESULTS_LIST)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix('?')
}

/// One page of the results' listing: the names after `after` (from the
/// first when `None`), at most `limit` of them.
#[derive(Debug, PartialEq, Eq)]
struct Page<'a> {
    after: Option<&'a str>,
    limit: usize,
}

impl<'a> Page<'a> {
    /// `after=<name>` (a result's name, [`result_name`]) and
    /// `limit=<n>` (1 to [`RESULTS_PAGE`], canonical decimal), each at
    /// most once, in any order; anything else is refused with the word
    /// the `400` carries.
    fn parse(query: &'a str) -> Result<Self, &'static str> {
        let mut page = Self {
            after: None,
            limit: RESULTS_PAGE,
        };
        let mut limited = false;
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            match pair.split_once('=') {
                Some(("after", name)) if page.after.is_none() => {
                    if result_name(name).is_none() {
                        return Err("bad_after");
                    }
                    page.after = Some(name);
                }
                Some(("limit", count)) if !limited => {
                    page.limit = parse_decimal(count)
                        .ok()
                        .and_then(|count| usize::try_from(count).ok())
                        .filter(|count| (1..=RESULTS_PAGE).contains(count))
                        .ok_or("bad_limit")?;
                    limited = true;
                }
                _ => return Err("bad_query"),
            }
        }
        Ok(page)
    }

    /// The page of `names` (in any order), and the name the next page
    /// starts after (`None` when none follow): sorted, those after
    /// `after`, each one `keep` takes (a result's directory), at most
    /// `limit`. `keep` is asked of the names in order, and of none past
    /// the page's last: a page costs `limit` looks however many results
    /// the spool holds, and none before `after`.
    fn cut<E>(
        &self,
        mut names: Vec<String>,
        mut keep: impl FnMut(&str) -> Result<bool, E>,
    ) -> Result<(Vec<String>, Option<String>), E> {
        names.sort_unstable();
        let mut candidates = names
            .into_iter()
            .filter(|name| self.after.is_none_or(|after| name.as_str() > after));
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

/// `<job>.<epoch>` checked part by part: a job id as the nodes' routes take
/// it (up to 128 bytes), a canonical decimal epoch.
fn result_name(name: &str) -> Option<(&str, u64)> {
    let (job, epoch) = name.rsplit_once('.')?;
    let epoch = parse_decimal(epoch).ok()?;
    is_job_id(job).then_some((job, epoch))
}

impl Admin {
    /// The bridge over `artifacts` and `results`, answering `token`; a
    /// result `in_flight` (the gateway's) is never removed.
    pub fn new(
        artifacts: PathBuf,
        results: PathBuf,
        token: AdminToken,
        in_flight: Arc<InFlight>,
    ) -> Self {
        Self {
            artifacts,
            results,
            token,
            in_flight,
            bridge: None,
            s3_offload: None,
            terminal_inflight: AtomicUsize::new(0),
            terminal_long_waits: AtomicUsize::new(0),
        }
    }

    /// Constructs the admin bridge with the live node [`TerminalBridge`] wired
    /// into `/internal/v1/terminals*`.
    pub fn with_bridge(
        artifacts: PathBuf,
        results: PathBuf,
        token: AdminToken,
        in_flight: Arc<InFlight>,
        bridge: Arc<TerminalBridge>,
    ) -> Self {
        Self {
            artifacts,
            results,
            token,
            in_flight,
            bridge: Some(bridge),
            s3_offload: None,
            terminal_inflight: AtomicUsize::new(0),
            terminal_long_waits: AtomicUsize::new(0),
        }
    }

    /// Attach an optional S3/R2/COS artifact offload mirror client.
    #[must_use]
    pub fn with_s3_offload(mut self, s3_offload: Option<Arc<S3Offload>>) -> Self {
        self.s3_offload = s3_offload;
        self
    }

    /// Whether the request carries the token, once.
    fn authorized(&self, request: &Request<'_>) -> bool {
        request
            .header("Authorization")
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|presented| self.token.matches(presented.trim().as_bytes()))
    }

    /// The answer to one request (module doc).
    pub fn handle(&self, request: &mut Request<'_>) -> Response {
        match self.handle_or_upgrade(request) {
            HandleOutcome::Response(response) => response,
            HandleOutcome::Upgrade(_) => error(400, "bad_request"),
        }
    }

    /// Answers one admin request, supporting `Upgrade: spawn-herdr-relay.v1` on
    /// `/internal/v1/terminals/<node>/<local>/attach`.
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
        let target = request.target.clone();
        let method = request.method.clone();
        if let Some(route) = parse_terminal_route(&target) {
            return self.handle_terminal_route(request, &method, len, &route);
        }
        HandleOutcome::Response(self.handle_artifact_or_result(&target, &method, len, request))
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
        let bodiless = |len: Option<u64>, f: &dyn Fn() -> Response| match len {
            None | Some(0) => HandleOutcome::Response(f()),
            Some(_) => HandleOutcome::Response(error(400, "unexpected_body")),
        };
        match *route {
            TerminalAdminRoute::List { scope } => {
                if method != "GET" {
                    return HandleOutcome::Response(error(405, "method_not_allowed"));
                }
                bodiless(len, &|| {
                    let list = bridge.list_terminals(scope);
                    json(200, &serde_json::json!({ "terminals": list }))
                })
            }
            TerminalAdminRoute::Snapshot { node, local, scope } => {
                if method != "GET" {
                    return HandleOutcome::Response(error(405, "method_not_allowed"));
                }
                bodiless(len, &|| {
                    let Some(_inflight) = SlotPermit::try_acquire(
                        &self.terminal_inflight,
                        MAX_CONCURRENT_TERMINAL_CALLS,
                    ) else {
                        return error(503, "terminal_busy");
                    };
                    match bridge.snapshot(node, local, scope, Duration::from_secs(10)) {
                        Ok(snap) => json(
                            200,
                            &serde_json::to_value(&snap).unwrap_or(serde_json::Value::Null),
                        ),
                        Err(err) => bridge_error_response(&err),
                    }
                })
            }
            TerminalAdminRoute::Rpc { node, local } => {
                self.handle_terminal_rpc(bridge, request, method, len, node, local)
            }
            TerminalAdminRoute::Attach {
                node,
                local,
                scope,
                cols,
                rows,
                mode,
            } => self.handle_terminal_attach(
                bridge,
                request,
                method,
                len,
                &TerminalAttachParams {
                    node,
                    local,
                    scope,
                    cols,
                    rows,
                    mode,
                },
            ),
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
    ) -> HandleOutcome {
        if method != "POST" {
            return HandleOutcome::Response(error(405, "method_not_allowed"));
        }
        let Some(n) = len else {
            return HandleOutcome::Response(error(400, "content_length"));
        };
        if n > MAX_BRIDGE_WS_PAYLOAD as u64 {
            return HandleOutcome::Response(error(413, "too_large"));
        }
        let mut buf = vec![0u8; usize::try_from(n).unwrap_or(0)];
        if request.body().read_exact(&mut buf).is_err() {
            return HandleOutcome::Response(error(400, "truncated_body"));
        }
        let Ok(body) = proto_json::parse::<AdminRpcBody>(&buf) else {
            return HandleOutcome::Response(error(400, "bad_rpc_body"));
        };
        if body.validate().is_err() {
            return HandleOutcome::Response(error(400, "invalid_rpc_command"));
        }
        let timeout = rpc_timeout(&body.command);
        let Some(_inflight) =
            SlotPermit::try_acquire(&self.terminal_inflight, MAX_CONCURRENT_TERMINAL_CALLS)
        else {
            return HandleOutcome::Response(error(503, "terminal_busy"));
        };
        let _long_wait = if timeout > LONG_TERMINAL_WAIT_THRESHOLD {
            let Some(permit) = SlotPermit::try_acquire(
                &self.terminal_long_waits,
                MAX_CONCURRENT_LONG_TERMINAL_WAITS,
            ) else {
                return HandleOutcome::Response(error(503, "terminal_busy"));
            };
            Some(permit)
        } else {
            None
        };
        HandleOutcome::Response(
            match bridge.rpc(node, local, body.scope, body.command, timeout) {
                Ok(res) => json(
                    200,
                    &serde_json::to_value(&res).unwrap_or(serde_json::Value::Null),
                ),
                Err(err) => bridge_error_response(&err),
            },
        )
    }

    fn handle_terminal_attach(
        &self,
        bridge: &Arc<TerminalBridge>,
        request: &Request<'_>,
        method: &str,
        len: Option<u64>,
        attach: &TerminalAttachParams<'_>,
    ) -> HandleOutcome {
        let TerminalAttachParams {
            node,
            local,
            scope,
            cols,
            rows,
            mode,
        } = *attach;
        if method != "GET" {
            return HandleOutcome::Response(error(405, "method_not_allowed"));
        }
        if !matches!(len, None | Some(0)) {
            return HandleOutcome::Response(error(400, "unexpected_body"));
        }
        let has_token = |name: &str, token: &str| {
            request.header_values(name).any(|value| {
                value
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case(token))
            })
        };
        if !has_token("Connection", "upgrade") || !has_token("Upgrade", ADMIN_RELAY_SUBPROTOCOL) {
            return HandleOutcome::Response(error(400, "upgrade_required"));
        }
        let Some(_inflight) =
            SlotPermit::try_acquire(&self.terminal_inflight, MAX_CONCURRENT_TERMINAL_CALLS)
        else {
            return HandleOutcome::Response(error(503, "terminal_busy"));
        };
        match bridge.prepare_attach(
            node,
            local,
            scope,
            cols,
            rows,
            mode,
            Duration::from_secs(10),
        ) {
            Ok(pending) => {
                let resize_flag = if pending.resize_notifications {
                    "1"
                } else {
                    "0"
                };
                let bridge_ref = Arc::clone(bridge);
                HandleOutcome::Upgrade(UpgradeResponse {
                    headers: vec![
                        ("Connection".to_string(), "Upgrade".to_string()),
                        ("Upgrade".to_string(), ADMIN_RELAY_SUBPROTOCOL.to_string()),
                        (
                            "X-Herdr-Resize-Notifications".to_string(),
                            resize_flag.to_string(),
                        ),
                        ("Cache-Control".to_string(), "no-store".to_string()),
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
        let bodiless = |answer: &dyn Fn() -> Response| match len {
            None | Some(0) => answer(),
            Some(_) => error(400, "unexpected_body"),
        };
        if let Some(address) = target.strip_prefix(ARTIFACTS) {
            let Ok(digest) = Digest::parse(address) else {
                return error(400, "bad_digest");
            };
            return match (method, len) {
                ("HEAD", _) => bodiless(&|| self.head_artifact(&digest)),
                ("PUT", Some(len)) => self.put_artifact(request, &digest, len),
                ("PUT", None) => error(400, "content_length"),
                _ => error(405, "method_not_allowed"),
            };
        }
        if target == MANIFEST {
            return match (method, len) {
                ("PUT", Some(len)) => self.put_manifest(request, len),
                ("PUT", None) => error(400, "content_length"),
                _ => error(405, "method_not_allowed"),
            };
        }
        if let Some(query) = results_query(target) {
            return match (method, Page::parse(query)) {
                ("GET", Ok(page)) => bodiless(&|| self.list_results(&page)),
                ("GET", Err(refused)) => error(400, refused),
                _ => error(405, "method_not_allowed"),
            };
        }
        if let Some(rest) = target.strip_prefix(RESULTS) {
            return match (method, rest.split_once('/')) {
                ("GET", Some((name, file))) => bodiless(&|| self.get_result(name, file)),
                ("DELETE", None) => bodiless(&|| self.delete_result(rest)),
                ("GET" | "DELETE", _) => error(400, "bad_result"),
                _ => error(405, "method_not_allowed"),
            };
        }
        error(404, "not_found")
    }

    /// The artifacts' root, opened: not itself a symlink ([`open_root`]).
    fn root(&self) -> io::Result<OwnedFd> {
        open_root(&self.artifacts)
    }

    /// `HEAD`: the artifact reached by `openat` from the root, through its
    /// algorithm and shard directories and to the file, none of them a
    /// symlink (a symlink anywhere is `404`, and nothing it names is
    /// touched); its mtime set to now on that descriptor (as a reused
    /// artifact's is on the integrator's side, so a sweep of old artifacts
    /// never takes one a job is about to name) and its size read from it.
    /// `200` only when the mtime was set.
    fn head_artifact(&self, digest: &Digest) -> Response {
        let opened = self.root().and_then(|root| {
            let algo = open_dir(&root, digest.algo().name())?;
            let shard = open_dir(&algo, digest.shard())?;
            Ok(File::from(rustix::fs::openat(
                &shard,
                digest.hex(),
                OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?))
        });
        let file = match opened {
            Ok(file) => file,
            Err(why) if absent(&why) => return error(404, "not_found"),
            Err(why) => return self.fault("open", &why),
        };
        let meta = match file.metadata() {
            Ok(meta) if meta.file_type().is_file() => meta,
            Ok(_) => return error(404, "not_found"),
            Err(why) => return self.fault("stat", &why),
        };
        if let Err(why) = file.set_modified(SystemTime::now()) {
            return self.fault("mtime", &why);
        }
        Response::bytes(200, Vec::new()).header(HEADER_ARTIFACT_SIZE, meta.len().to_string())
    }

    /// The shard directory an artifact goes in: the algorithm and shard
    /// directories made when missing, none of them a symlink, and each
    /// parent synced (the root, the algorithm's) whether its entry is new
    /// or not ([`make_dir`]).
    fn shard_dir(&self, digest: &Digest) -> io::Result<OwnedFd> {
        let root = self.root()?;
        let algo = make_dir(&root, digest.algo().name())?;
        make_dir(&algo, digest.shard())
    }

    /// A new scratch file in `<artifacts>/.tmp`, the root and `.tmp` each
    /// reached without following a symlink (created here, so a refusal
    /// comes before any `100 Continue`).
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

    /// `PUT` of an artifact: `len` bytes streamed to a scratch file, hashed
    /// as they come, then renamed to its address only when they hash to it.
    fn put_artifact(&self, request: &mut Request<'_>, digest: &Digest, len: u64) -> Response {
        if len > MAX_ARTIFACT {
            return error(413, "too_large");
        }
        // Where it goes, made and checked (no symlink on the way) before
        // any body is taken: a refusal comes before `100 Continue`.
        let shard = match self.shard_dir(digest) {
            Ok(shard) => shard,
            Err(why) => return self.fault("shard", &why),
        };
        let (scratch, file) = match self.scratch("artifact") {
            Ok(scratch) => scratch,
            Err(why) => return self.fault("scratch", &why),
        };
        // The first body read says `100 Continue`.
        let got = match stream(file, request.body(), len) {
            Ok(Some(got)) => got,
            Ok(None) => return error(400, "short_body"),
            Err(why) => return self.fault("upload", &why),
        };
        if got != digest.hex() {
            return error(400, "digest_mismatch");
        }
        if let Err(why) = scratch.persist(&shard, digest.hex()) {
            return self.fault("rename", &why);
        }
        if let Some(s3) = &self.s3_offload {
            let local_path = artifacts::artifact_path(&self.artifacts, digest);
            if let Err(why) = s3.mirror_put(digest, &local_path, len) {
                eprintln!("spawn-node-gateway: s3 offload mirror failed for {digest}: {why}");
            }
        }
        json(
            200,
            &serde_json::json!({"ok": true, "digest": digest.to_string(), "size": len}),
        )
    }

    /// `PUT` of the registry manifest: checked by the very
    /// [`artifacts::manifest_body`] that serves it (read back through the
    /// scratch directory's descriptor, never its path), then renamed into
    /// place.
    fn put_manifest(&self, request: &mut Request<'_>, len: u64) -> Response {
        if len > MAX_MANIFEST {
            return error(413, "too_large");
        }
        let (scratch, file) = match self.scratch("manifest") {
            Ok(scratch) => scratch,
            Err(why) => return self.fault("scratch", &why),
        };
        match stream(file, request.body(), len) {
            Ok(Some(_)) => {}
            Ok(None) => return error(400, "short_body"),
            Err(why) => return self.fault("manifest", &why),
        }
        let bytes = match scratch.read_back(MAX_MANIFEST) {
            Ok(bytes) => bytes,
            Err(why) => return self.fault("manifest", &why),
        };
        if let Err(refused) = artifacts::manifest_of(&bytes, 0, None) {
            let why = match refused {
                artifacts::ManifestError::Invalid(why) => why,
                artifacts::ManifestError::Missing => "not a regular file".to_string(),
            };
            return json(
                400,
                &serde_json::json!({"error": "bad_manifest", "why": why}),
            );
        }
        let placed = self
            .root()
            .and_then(|root| scratch.persist(&root, REGISTRY_MANIFEST));
        if let Err(why) = placed {
            return self.fault("manifest", &why);
        }
        json(200, &serde_json::json!({"ok": true, "size": len}))
    }

    /// `GET` of one file of a stored result: the result's directory and the
    /// file each opened without following a symlink (`openat`), the file a
    /// regular one.
    fn get_result(&self, name: &str, file: &str) -> Response {
        if result_name(name).is_none() {
            return error(400, "bad_result");
        }
        if !RESULT_FILES.contains(&file) {
            return error(400, "bad_result_file");
        }
        // The spool itself missing or unusable is the gateway's trouble
        // (503), never a missing result (404).
        let root = match self.results_root() {
            Ok(root) => root,
            Err(why) => return self.fault("results", &why),
        };
        let opened = rustix::fs::openat(
            &root,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .and_then(|dir| {
            rustix::fs::openat(
                &dir,
                file,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
        })
        .map(File::from)
        .map_err(io::Error::from);
        let file = match opened {
            Ok(file) => file,
            Err(why) if absent(&why) => return error(404, "not_found"),
            Err(why) => return self.fault("result", &why),
        };
        match file.metadata() {
            Ok(meta) if meta.file_type().is_file() => Response {
                status: 200,
                headers: Vec::new(),
                body: Body::File {
                    file,
                    offset: 0,
                    len: meta.len(),
                },
            }
            .header("Content-Type", "application/octet-stream"),
            Ok(_) => error(404, "not_found"),
            Err(why) => self.fault("result", &why),
        }
    }

    /// `GET` of the stored results' names: every entry of the spool, read
    /// from its descriptor, that is a result's name ([`result_name`]) and a
    /// directory itself (a symlink, a file or any other name is left out,
    /// and nothing is followed), sorted; one `page` of them ([`Page::cut`]),
    /// so an answer stays small however many results a backlog left, and
    /// only the names the page needs are looked at (`statat`).
    fn list_results(&self, page: &Page<'_>) -> Response {
        let root = match self.results_root() {
            Ok(root) => root,
            Err(why) => return self.fault("results", &why),
        };
        let listed = rustix::fs::Dir::read_from(&root).and_then(|dir| {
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
                    Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory),
                    // Gone meanwhile (reclaimed): not listed.
                    Err(errno) if errno == Errno::NOENT => Ok(false),
                    Err(errno) => Err(errno),
                }
            })
        });
        match listed {
            Ok((names, next)) => json(
                200,
                &serde_json::json!({ "results": names, "next_after": next }),
            ),
            Err(errno) => self.fault("results", &errno.into()),
        }
    }

    /// `DELETE` of a stored result's directory (the integrator judged it
    /// and settled it), never while a node uploads it: the result's upload
    /// claim is held while it goes, so none starts meanwhile.
    fn delete_result(&self, name: &str) -> Response {
        if result_name(name).is_none() {
            return error(400, "bad_result");
        }
        let Some(_claim) = self.in_flight.claim(name) else {
            return error(409, "upload_in_flight");
        };
        // Everything below is reached from the spool's descriptor, never
        // by path: a spool replaced meanwhile is never touched.
        let root = match self.results_root() {
            Ok(root) => root,
            Err(why) => return self.fault("results", &why),
        };
        let stat = match rustix::fs::statat(&root, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            // Only a result missing under the open spool is `404`.
            Err(errno) if errno == Errno::NOENT => return error(404, "not_found"),
            Err(errno) => return self.fault("delete", &errno.into()),
        };
        // Never followed: a link in the spool goes, not what it names.
        let removed = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            CString::new(name)
                .map_err(io::Error::other)
                .and_then(|name| remove_tree_at(&root, &name))
        } else {
            gone_ok(rustix::fs::unlinkat(&root, name, AtFlags::empty()))
        };
        match removed {
            Ok(()) => json(200, &serde_json::json!({"ok": true})),
            Err(why) => self.fault("delete", &why),
        }
    }

    /// The results' spool (a configured path: followed), opened as a
    /// directory; missing or not one is an error, which the handlers answer
    /// `503`: only a result missing under a live spool is `404`.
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

/// An unlink's outcome, an entry already gone counted as removed (a race
/// with another remover).
fn gone_ok(unlinked: rustix::io::Result<()>) -> io::Result<()> {
    match unlinked {
        Err(errno) if errno == Errno::NOENT => Ok(()),
        other => other.map_err(io::Error::from),
    }
}

/// The directory `name` under `at` and everything in it removed, every
/// entry reached by `openat`/`unlinkat` from its parent's descriptor and
/// none followed (a symlink inside is removed, not what it names).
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

/// `len` bytes of `body` into `file`, hashed as written and synced: their
/// hex SHA-256, or `None` when the body ended short (or stalled past its
/// deadline, or a drain cut it off).
fn stream(mut file: File, body: &mut impl io::Read, len: u64) -> io::Result<Option<String>> {
    let mut hasher = Sha256::new();
    let mut limited = body.take(len);
    let mut buffer = vec![0_u8; 256 * 1024];
    let mut total = 0_u64;
    loop {
        let read = match limited.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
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

/// A worker of the admin listener (no database).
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
    Attach {
        node: &'a str,
        local: &'a str,
        scope: BridgeScope,
        cols: u16,
        rows: u16,
        mode: BridgeAttachMode,
    },
}

#[derive(Clone, Copy)]
struct TerminalAttachParams<'a> {
    node: &'a str,
    local: &'a str,
    scope: BridgeScope,
    cols: u16,
    rows: u16,
    mode: BridgeAttachMode,
}

fn parse_scope_query(query: &str) -> Result<BridgeScope, ()> {
    for part in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = part.split_once('=')
            && k == "scope"
        {
            return match v {
                "spawn_managed_only" => Ok(BridgeScope::SpawnManagedOnly),
                "all" => Ok(BridgeScope::All),
                _ => Err(()),
            };
        }
    }
    Ok(BridgeScope::SpawnManagedOnly)
}

fn parse_attach_dims(query: &str) -> (u16, u16) {
    let mut cols: u16 = 80;
    let mut rows: u16 = 24;
    for part in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = part.split_once('=')
            && let Ok(n) = parse_decimal(v)
        {
            if k == "cols" {
                cols = u16::try_from(n.clamp(1, 512)).unwrap_or(80);
            } else if k == "rows" {
                rows = u16::try_from(n.clamp(1, 256)).unwrap_or(24);
            }
        }
    }
    (cols, rows)
}

/// Parses the optional attach `mode` query parameter
/// (`observe` | `interactive`). Absent/empty defaults to [`BridgeAttachMode::Observe`]
/// for full backward compatibility; an explicit unknown value is an error so
/// the route parser fails closed instead of silently downgrading.
fn parse_attach_mode_query(query: &str) -> Result<BridgeAttachMode, ()> {
    for part in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = part.split_once('=')
            && k == "mode"
        {
            return BridgeAttachMode::parse(v).ok_or(());
        }
    }
    Ok(BridgeAttachMode::Observe)
}

fn parse_terminal_route(target: &str) -> Option<TerminalAdminRoute<'_>> {
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target, ""),
    };
    if path == TERMINALS_LIST {
        let scope = parse_scope_query(query).ok()?;
        return Some(TerminalAdminRoute::List { scope });
    }
    let rest = path.strip_prefix(TERMINALS_PREFIX)?;
    let (node, after_node) = rest.split_once('/')?;
    let (local, action) = after_node.split_once('/')?;
    if !is_safe_node_name(node) || !is_safe_local_terminal(local) {
        return None;
    }
    match action {
        "snapshot" => Some(TerminalAdminRoute::Snapshot {
            node,
            local,
            scope: parse_scope_query(query).ok()?,
        }),
        "rpc" if query.is_empty() => Some(TerminalAdminRoute::Rpc { node, local }),
        "attach" => {
            let scope = parse_scope_query(query).ok()?;
            let (cols, rows) = parse_attach_dims(query);
            let mode = parse_attach_mode_query(query).ok()?;
            Some(TerminalAdminRoute::Attach {
                node,
                local,
                scope,
                cols,
                rows,
                mode,
            })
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
        &serde_json::json!({
            "error": err.message,
            "kind": err.kind,
        }),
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
        _ => return Duration::from_secs(10),
    };
    Duration::from_millis(wait_ms.min(120_000)).saturating_add(Duration::from_secs(5))
}

/// Connection deadlines for the loopback-only admin bridge.
///
/// Artifacts (baseline bundles and controller packs, up to tens of MiB) travel over
/// slow international SSH tunnels (~80-120 KiB/s in evening congestion), where the
/// public gateway's 256 KiB/s body rate floor causes false `400 short_body` aborts.
/// Per-read stall detection (`http::READ_TIMEOUT = 15s`) still cuts stalled sockets.
pub const ADMIN_TIMEOUTS: http::Timeouts = http::Timeouts {
    idle: Duration::from_secs(65),
    head: Duration::from_secs(10),
    body_base: Duration::from_mins(1),
    body_min_rate: 32 * 1024,
    drain_bytes: 4 * 1024 * 1024,
    drain_time: Duration::from_secs(2),
};

/// Serve the bridge on `listener`, which must be bound to a loopback
/// address (refused otherwise, whatever the configuration said).
pub fn spawn(listener: TcpListener, admin: &Arc<Admin>) -> io::Result<http::Server> {
    spawn_with(listener, admin, ADMIN_TIMEOUTS)
}

/// [`spawn`] with other connection deadlines.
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
    // Only the bridge's drains stop reading early: an upload still
    // streaming is cut off in time for its scratch file to be removed.
    http::spawn_cutting_early(listener, WORKERS, timeouts, http::DRAIN_HEADROOM, || {
        Worker(Arc::clone(admin))
    })
}

/// Whether a request target of the nodes' listener names an admin route:
/// those are never served there.
pub fn is_internal(target: &str) -> bool {
    target.starts_with(PREFIX) || target == PREFIX.trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "spawn-node-gateway-admin-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_token_is_long_visible_and_compared_whole() {
        assert!(AdminToken::new("short").is_err());
        assert!(AdminToken::new("sixteen bytes!!!").is_err(), "a space");
        let token = AdminToken::new("0123456789abcdef").unwrap();
        assert!(token.matches(b"0123456789abcdef"));
        assert!(!token.matches(b"0123456789abcdeF"));
        assert!(!token.matches(b"0123456789abcdef0"));
        assert!(!token.matches(b""));
        assert_eq!(format!("{token:?}"), "AdminToken(<hidden>)");
    }

    #[test]
    fn a_token_file_is_private_regular_bounded_and_trimmed() {
        let dir = scratch_dir("token");
        let path = dir.join("token");
        let secret = "tok-0123456789abcdef-secret";
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        let mode = |mode: u32| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o600);
        assert!(AdminToken::load(&path).unwrap().matches(secret.as_bytes()));
        mode(0o400);
        assert!(AdminToken::load(&path).is_ok());
        for loose in [0o644, 0o640, 0o700, 0o604, 0o1600, 0o2600, 0o4600] {
            mode(loose);
            let set = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            if set != loose {
                // This system would not set that bit: nothing to refuse.
                continue;
            }
            let refused = AdminToken::load(&path).unwrap_err();
            assert!(refused.contains("mode"), "{loose:o}: {refused}");
            assert!(!refused.contains(secret), "never the token");
        }
        mode(0o600);
        std::fs::write(&path, "\n").unwrap();
        assert!(AdminToken::load(&path).is_err(), "empty");
        std::fs::write(&path, "too-short\n").unwrap();
        assert!(AdminToken::load(&path).is_err(), "under 16 bytes");
        std::fs::write(&path, "x".repeat(4096)).unwrap();
        assert!(AdminToken::load(&path).is_ok(), "4096 bytes is the most");
        std::fs::write(&path, "x".repeat(4097)).unwrap();
        let over = AdminToken::load(&path).unwrap_err();
        assert!(over.contains("over"), "{over}");

        let link = dir.join("link");
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(
            AdminToken::load(&link).is_err(),
            "a symlink is not followed"
        );
        assert!(AdminToken::load(&dir).is_err(), "a directory");
        assert!(AdminToken::load(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn result_names_are_a_job_and_a_canonical_epoch_each_checked() {
        assert_eq!(result_name("gate-1.3"), Some(("gate-1", 3)));
        assert_eq!(result_name("gate.v2-x.12"), Some(("gate.v2-x", 12)));
        let longest = "j".repeat(128);
        assert_eq!(
            result_name(&format!("{longest}.7")),
            Some((longest.as_str(), 7)),
            "a 128-byte job id with its epoch"
        );
        let too_long = "j".repeat(129);
        assert_eq!(result_name(&format!("{too_long}.7")), None);
        for bad in [
            "gate-1",
            "gate-1.",
            ".3",
            "...3",
            "gate-1.03",
            "a/b.1",
            "..",
            "gate-1.-1",
            "x.1e3",
        ] {
            assert_eq!(result_name(bad), None, "{bad}");
        }
        assert!(is_internal("/internal/v1/results/x.1/log"));
        assert!(is_internal("/internal"));
        assert!(!is_internal("/internalx"));
        assert!(!is_internal("/node/v1/heartbeat"));
    }

    #[test]
    fn a_results_page_names_a_result_to_start_after_and_a_bounded_limit() {
        assert_eq!(results_query("/internal/v1/results"), Some(""));
        assert_eq!(
            results_query("/internal/v1/results?after=a.1"),
            Some("after=a.1")
        );
        assert_eq!(results_query("/internal/v1/resultsx"), None);
        assert_eq!(results_query("/internal/v1/results/a.1"), None);
        let first = Page {
            after: None,
            limit: RESULTS_PAGE,
        };
        assert_eq!(Page::parse(""), Ok(first));
        assert_eq!(
            Page::parse("limit=2&after=agent-a.1"),
            Ok(Page {
                after: Some("agent-a.1"),
                limit: 2
            })
        );
        assert_eq!(
            Page::parse("limit=1000"),
            Ok(Page {
                after: None,
                limit: RESULTS_PAGE
            })
        );
        for (query, refused) in [
            ("after=..", "bad_after"),
            ("after=a/b.1", "bad_after"),
            ("after=", "bad_after"),
            ("after=agent-a", "bad_after"),
            ("limit=0", "bad_limit"),
            ("limit=1001", "bad_limit"),
            ("limit=02", "bad_limit"),
            ("limit=", "bad_limit"),
            ("after=a.1&after=b.1", "bad_query"),
            ("limit=1&limit=2", "bad_query"),
            ("before=a.1", "bad_query"),
            ("after", "bad_query"),
        ] {
            assert_eq!(Page::parse(query), Err(refused), "{query}");
        }

        let names = || {
            ["d.1", "b.1", "a.1", "c.1"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        let every = |_: &str| Ok::<bool, ()>(true);
        let page = |after, limit| Page { after, limit }.cut(names(), every).expect("cut");
        assert_eq!(
            page(None, 2),
            (vec!["a.1".into(), "b.1".into()], Some("b.1".into()))
        );
        assert_eq!(
            page(Some("b.1"), 2),
            (vec!["c.1".into(), "d.1".into()], None),
            "a page that holds the rest names no next"
        );
        assert_eq!(
            page(Some("a.5"), 1),
            (vec!["b.1".into()], Some("b.1".into())),
            "after a name no longer stored: strictly greater"
        );
        assert_eq!(page(Some("d.1"), 2), (Vec::new(), None));
        assert_eq!(page(None, RESULTS_PAGE).1, None);
    }

    #[test]
    fn a_results_page_looks_at_no_name_before_after_or_past_its_last() {
        let names: Vec<String> = (0..50).rev().map(|n| format!("job-{n:02}.1")).collect();
        // Every third name is no directory (a file, a link): left out.
        let mut looked = Vec::new();
        let (page, next) = Page {
            after: Some("job-09.1"),
            limit: 4,
        }
        .cut(names.clone(), |name| {
            looked.push(name.to_string());
            Ok::<bool, ()>(!name.ends_with("2.1"))
        })
        .expect("cut");
        assert_eq!(page, ["job-10.1", "job-11.1", "job-13.1", "job-14.1"]);
        assert_eq!(next.as_deref(), Some("job-14.1"));
        assert_eq!(
            looked,
            ["job-10.1", "job-11.1", "job-12.1", "job-13.1", "job-14.1"],
            "five looks for a page of four, none before `after` or past its last"
        );

        // A look that fails ends the page with its error.
        let failed = Page {
            after: None,
            limit: 10,
        }
        .cut(names, |name| {
            if name == "job-03.1" {
                Err("io")
            } else {
                Ok(true)
            }
        });
        assert_eq!(failed, Err("io"));
    }

    #[test]
    fn one_bridge_owns_the_scratch_directory_and_sweeps_only_its_own_files() {
        let dir = scratch_dir("sweep");
        let (held, swept) = claim_scratch(&dir).unwrap();
        assert_eq!(swept, 0, "nothing to sweep yet");
        let tmp = dir.join(".tmp");
        let abandoned = [
            tmp.join(scratch_name("artifact")),
            tmp.join(scratch_name("manifest")),
        ];
        for file in &abandoned {
            std::fs::write(file, b"half").unwrap();
        }
        std::fs::write(tmp.join(".copy-1-2-3"), b"the integrator's").unwrap();

        // A second bridge while the first holds the lock: refused, nothing
        // swept.
        let refused = claim_scratch(&dir).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock, "{refused}");
        assert!(
            abandoned.iter().all(|file| file.exists()),
            "nothing removed"
        );

        // The lock lives beside the scratch directory, never in it: what
        // cleans `.tmp` (`spawn gc`) cannot remove it.
        assert!(dir.join(LOCK_NAME).is_file());
        assert!(!tmp.join(LOCK_NAME).exists());

        // Once it is gone, the next start sweeps the bridge's own files,
        // never anyone else's.
        drop(held);
        let (held, swept) = claim_scratch(&dir).unwrap();
        assert_eq!(swept, 2);
        let left: Vec<_> = std::fs::read_dir(&tmp)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from(".copy-1-2-3")]);
        assert!(dir.join(LOCK_NAME).is_file(), "never swept");
        drop(held);

        // A symlinked `.tmp`, or a symlinked root: refused, and nothing
        // where they point is touched.
        let elsewhere = scratch_dir("sweep-elsewhere");
        std::fs::write(elsewhere.join(scratch_name("artifact")), b"theirs").unwrap();
        std::fs::remove_dir_all(&tmp).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &tmp).unwrap();
        assert!(claim_scratch(&dir).is_err(), "a symlinked .tmp");
        let linked = dir.with_extension("link");
        let _ = std::fs::remove_file(&linked);
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        assert!(claim_scratch(&linked).is_err(), "a symlinked root");
        // Nor through it by a `.`, a `..` or a trailing slash.
        for through in [
            linked.join("."),
            linked.join("sub").join(".."),
            PathBuf::from(format!("{}/", linked.display())),
        ] {
            assert!(!plain_dir(&through), "{}", through.display());
            assert!(claim_scratch(&through).is_err(), "{}", through.display());
        }
        assert!(plain_dir(&dir) && plain_dir(Path::new("/srv/a")));
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        assert!(!elsewhere.join(LOCK_NAME).exists());
        std::fs::remove_file(&linked).unwrap();
        std::fs::remove_dir_all(&elsewhere).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn attach_mode_query_and_route_parsing() {
        assert_eq!(parse_attach_mode_query(""), Ok(BridgeAttachMode::Observe));
        assert_eq!(
            parse_attach_mode_query("scope=all"),
            Ok(BridgeAttachMode::Observe)
        );
        assert_eq!(
            parse_attach_mode_query("mode=observe&cols=80"),
            Ok(BridgeAttachMode::Observe)
        );
        assert_eq!(
            parse_attach_mode_query("cols=120&rows=40&mode=interactive"),
            Ok(BridgeAttachMode::Interactive)
        );
        assert!(parse_attach_mode_query("mode=rw").is_err());
        assert!(parse_attach_mode_query("mode=INTERACTIVE").is_err());

        // The full route carries the parsed mode through to the attach params.
        let route = parse_terminal_route(
            "/internal/v1/terminals/n199/tmux-p0/attach?scope=all&cols=132&rows=43&mode=interactive",
        )
        .expect("attach route parses");
        match route {
            TerminalAdminRoute::Attach {
                node,
                local,
                scope,
                cols,
                rows,
                mode,
            } => {
                assert_eq!(node, "n199");
                assert_eq!(local, "tmux-p0");
                assert_eq!(scope, BridgeScope::All);
                assert_eq!((cols, rows), (132, 43));
                assert_eq!(mode, BridgeAttachMode::Interactive);
            }
            other => panic!("expected Attach route, got {other:?}"),
        }

        // Absent mode defaults to observe (back-compat with old CLI clients).
        let route = parse_terminal_route(
            "/internal/v1/terminals/orb/t1/attach?scope=spawn_managed_only&cols=80&rows=24",
        )
        .expect("legacy attach route parses");
        match route {
            TerminalAdminRoute::Attach { mode, .. } => {
                assert_eq!(mode, BridgeAttachMode::Observe);
            }
            other => panic!("expected Attach route, got {other:?}"),
        }

        // An unknown mode makes the route miss (fail-closed, same as bad scope).
        assert!(
            parse_terminal_route("/internal/v1/terminals/orb/t1/attach?mode=readwrite").is_none()
        );
    }

    #[test]
    fn put_artifact_mirrors_to_s3_and_fails_open_on_transient_error() {
        use std::io::BufRead as _;

        let dir = scratch_dir("put-s3");
        let (art, res) = (dir.join("art"), dir.join("res"));
        std::fs::create_dir_all(&art).unwrap();
        std::fs::create_dir_all(&res).unwrap();
        let token_str = "admin-s3-test-token-012345";
        let payload = b"artifact-payload-for-s3-mirror-test";
        let digest = spawn_cas::sha256_of(payload);

        let s3_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let s3_addr = s3_listener.local_addr().unwrap();
        let s3_srv = std::thread::spawn(move || {
            for (status, reason) in [("404", "Not Found"), ("200", "OK"), ("500", "Error")] {
                let (mut stream, _) = s3_listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut clen = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let t = line.trim_end_matches(['\r', '\n']);
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                if clen > 0 {
                    let mut sink = vec![0u8; clen];
                    reader.read_exact(&mut sink).unwrap();
                }
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        });

        let creds = crate::s3_offload::S3Credentials::from_parts("AKADM", "SKADM").unwrap();
        let s3 = Arc::new(
            S3Offload::new_for_loopback_test(
                &format!("http://{s3_addr}"),
                "bkt",
                4,
                creds,
                art.clone(),
            )
            .unwrap(),
        );
        let admin = Admin::new(
            art.clone(),
            res,
            AdminToken::new(token_str).unwrap(),
            Arc::new(InFlight::default()),
        )
        .with_s3_offload(Some(Arc::clone(&s3)));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = spawn(listener, &Arc::new(admin)).unwrap();
        let send_put = |d: &Digest, bytes: &[u8]| {
            let mut tcp = std::net::TcpStream::connect(server.addr()).unwrap();
            write!(
                tcp,
                "PUT /internal/v1/artifacts/{d} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token_str}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            ).unwrap();
            tcp.write_all(bytes).unwrap();
            let mut resp = String::new();
            tcp.read_to_string(&mut resp).unwrap();
            resp
        };

        assert!(send_put(&digest, payload).starts_with("HTTP/1.1 200"));
        assert!(s3.has_mirrored(&digest));

        // Transient 500 from S3 still commits locally and returns HTTP 200 (fail-open).
        let p2 = b"second-artifact-fail-open";
        let d2 = spawn_cas::sha256_of(p2);
        assert!(send_put(&d2, p2).starts_with("HTTP/1.1 200"));
        assert!(artifacts::artifact_path(&art, &d2).is_file());
        assert!(!s3.has_mirrored(&d2));

        s3_srv.join().unwrap();
        assert!(server.drain(Duration::from_secs(2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_timeouts_allow_slow_uplink_artifact_uploads() {
        assert_eq!(ADMIN_TIMEOUTS.body_min_rate, 32 * 1024);
        assert!(ADMIN_TIMEOUTS.body(6_780_766) >= Duration::from_secs(260));
        assert!(ADMIN_TIMEOUTS.body(50 * 1024 * 1024) >= Duration::from_secs(1600));
    }
}
