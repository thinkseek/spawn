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
//! | `GET /internal/v1/results/<job>.<epoch>/<file>` | `meta.json`, `log`, `verdict` or `bundle`: the bytes, or `404` |
//! | `DELETE /internal/v1/results/<job>.<epoch>` | the result's directory removed: `200`, or `404` when absent |
//!
//! A body is framed by exactly one `Content-Length` (no `Transfer-Encoding`).
//! Answers are small JSON objects (`{"ok":true,…}` or `{"error":"…"}`), or a
//! result file's bytes.

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use sha2::{Digest as _, Sha256};
use spawn_cas::Digest;
use spawn_node_proto::codec::{hex, parse_decimal};
use spawn_node_proto::is_job_id;

use crate::artifacts::{self, MAX_MANIFEST, REGISTRY_MANIFEST};
use crate::http::{self, Body, Request, Response};
use crate::results;

/// Every admin route starts with this.
pub const PREFIX: &str = "/internal/";
const ARTIFACTS: &str = "/internal/v1/artifacts/";
const MANIFEST: &str = "/internal/v1/registry-manifest";
const RESULTS: &str = "/internal/v1/results/";
/// The response header carrying an artifact's size on a `HEAD` hit.
pub const HEADER_ARTIFACT_SIZE: &str = "Spawn-Artifact-Size";
/// The largest artifact taken: a baseline bundle or a cargo registry pack.
pub const MAX_ARTIFACT: u64 = 16 * 1024 * 1024 * 1024;
/// The fewest bytes a token may have.
pub const MIN_TOKEN: usize = 16;
/// The most bytes a token file may hold.
const MAX_TOKEN_FILE: u64 = 4096;
/// The result files the bridge reads back.
pub const RESULT_FILES: [&str; 4] = [results::META, results::LOG, "verdict", "bundle"];
/// Worker threads of the admin listener: one integrator, a few requests.
pub const WORKERS: usize = 2;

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

    /// The token of `path`: a regular file (not a symlink), mode 0400 or
    /// 0600 (nothing for group or others), its trimmed content at least
    /// [`MIN_TOKEN`] visible ASCII bytes.
    pub fn load(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let meta = std::fs::symlink_metadata(path)
            .map_err(|error| format!("admin token file {shown}: {error}"))?;
        if !meta.file_type().is_file() {
            return Err(format!("admin token file {shown} must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(format!(
                    "admin token file {shown} has mode {mode:o}: must be 0400 or 0600"
                ));
            }
        }
        if meta.len() > MAX_TOKEN_FILE {
            return Err(format!(
                "admin token file {shown} is over {MAX_TOKEN_FILE} bytes"
            ));
        }
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|file| file.take(MAX_TOKEN_FILE).read_to_end(&mut bytes))
            .map_err(|error| format!("admin token file {shown}: {error}"))?;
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

/// The bridge over the gateway's two directories.
#[derive(Debug)]
pub struct Admin {
    artifacts: PathBuf,
    results: PathBuf,
    token: AdminToken,
}

/// A scratch name, never reused by this process.
fn scratch_name(tag: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!(
        ".admin-{tag}-{}-{}-{nanos}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn json(status: u16, value: &serde_json::Value) -> Response {
    Response::bytes(status, value.to_string().into_bytes())
        .header("Content-Type", "application/json")
}

fn error(status: u16, word: &str) -> Response {
    json(status, &serde_json::json!({ "error": word }))
}

/// A file removed, a missing one ignored.
fn discard(path: &Path) {
    let _ = std::fs::remove_file(path);
}

impl Admin {
    /// The bridge over `artifacts` and `results`, answering `token`.
    pub fn new(artifacts: PathBuf, results: PathBuf, token: AdminToken) -> Self {
        Self {
            artifacts,
            results,
            token,
        }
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
        if !self.authorized(request) {
            return error(401, "unauthorized").header("WWW-Authenticate", "Bearer");
        }
        let target = request.target.clone();
        let method = request.method.clone();
        if let Some(address) = target.strip_prefix(ARTIFACTS) {
            let Ok(digest) = Digest::parse(address) else {
                return error(400, "bad_digest");
            };
            return match method.as_str() {
                "HEAD" => self.head_artifact(&digest),
                "PUT" => self.put_artifact(request, &digest),
                _ => error(405, "method_not_allowed"),
            };
        }
        if target == MANIFEST {
            return match method.as_str() {
                "PUT" => self.put_manifest(request),
                _ => error(405, "method_not_allowed"),
            };
        }
        if let Some(rest) = target.strip_prefix(RESULTS) {
            return match (method.as_str(), rest.split_once('/')) {
                ("GET", Some((name, file))) => self.get_result(name, file),
                ("DELETE", None) => self.delete_result(rest),
                ("GET" | "DELETE", _) => error(400, "bad_result"),
                _ => error(405, "method_not_allowed"),
            };
        }
        error(404, "not_found")
    }

    /// `HEAD`: present (a regular file) or not; a hit's mtime is set to now
    /// as a reused artifact's is on the integrator's side, so a sweep of old
    /// artifacts never takes one a job is about to name.
    fn head_artifact(&self, digest: &Digest) -> Response {
        let path = artifacts::artifact_path(&self.artifacts, digest);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {
                if let Err(why) = OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .and_then(|file| file.set_modified(SystemTime::now()))
                {
                    eprintln!(
                        "spawn-node-gateway: admin: {}: mtime: {why}",
                        path.display()
                    );
                }
                Response::bytes(200, Vec::new())
                    .header(HEADER_ARTIFACT_SIZE, meta.len().to_string())
            }
            _ => Response::bytes(404, Vec::new()),
        }
    }

    /// The one canonical `Content-Length` of a body, at most `cap`.
    fn length(request: &Request<'_>, cap: u64) -> Result<u64, Response> {
        if request.header_count("Transfer-Encoding") > 0 {
            return Err(error(400, "transfer_encoding"));
        }
        let len = request
            .header("Content-Length")
            .and_then(|value| parse_decimal(value).ok())
            .ok_or_else(|| error(400, "content_length"))?;
        if len > cap {
            return Err(error(413, "too_large"));
        }
        Ok(len)
    }

    /// The scratch directory, on the artifacts' filesystem.
    fn scratch(&self, tag: &str) -> io::Result<PathBuf> {
        let dir = self.artifacts.join(".tmp");
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join(scratch_name(tag)))
    }

    /// `PUT` of an artifact: `len` bytes streamed to a scratch file, hashed
    /// as they come, then renamed to its address only when they hash to it.
    fn put_artifact(&self, request: &mut Request<'_>, digest: &Digest) -> Response {
        let len = match Self::length(request, MAX_ARTIFACT) {
            Ok(len) => len,
            Err(response) => return response,
        };
        let scratch = match self.scratch("artifact") {
            Ok(scratch) => scratch,
            Err(why) => return self.fault("scratch", &why),
        };
        let streamed = stream(&scratch, request.body(), len);
        let hex_got = match streamed {
            Ok(Some(hex_got)) => hex_got,
            Ok(None) => {
                discard(&scratch);
                return error(400, "short_body");
            }
            Err(why) => {
                discard(&scratch);
                return self.fault("upload", &why);
            }
        };
        if hex_got != digest.hex() {
            discard(&scratch);
            return error(400, "digest_mismatch");
        }
        let target = artifacts::artifact_path(&self.artifacts, digest);
        let placed = target
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::rename(&scratch, &target));
        if let Err(why) = placed {
            discard(&scratch);
            return self.fault("rename", &why);
        }
        json(
            200,
            &serde_json::json!({"ok": true, "digest": digest.to_string(), "size": len}),
        )
    }

    /// `PUT` of the registry manifest: checked by the very
    /// [`artifacts::manifest_body`] that serves it, then renamed into place.
    fn put_manifest(&self, request: &mut Request<'_>) -> Response {
        let len = match Self::length(request, MAX_MANIFEST) {
            Ok(len) => len,
            Err(response) => return response,
        };
        let mut bytes = Vec::new();
        if request.body().take(len).read_to_end(&mut bytes).is_err() || bytes.len() as u64 != len {
            return error(400, "short_body");
        }
        let scratch = match self.scratch("manifest") {
            Ok(scratch) => scratch,
            Err(why) => return self.fault("scratch", &why),
        };
        let written = File::create(&scratch).and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        });
        if let Err(why) = written {
            discard(&scratch);
            return self.fault("manifest", &why);
        }
        if let Err(refused) = artifacts::manifest_body(&scratch, 0) {
            discard(&scratch);
            let why = match refused {
                artifacts::ManifestError::Invalid(why) => why,
                artifacts::ManifestError::Missing => "not a regular file".to_string(),
            };
            return json(
                400,
                &serde_json::json!({"error": "bad_manifest", "why": why}),
            );
        }
        if let Err(why) = std::fs::rename(&scratch, self.artifacts.join(REGISTRY_MANIFEST)) {
            discard(&scratch);
            return self.fault("manifest", &why);
        }
        json(200, &serde_json::json!({"ok": true, "size": len}))
    }

    /// `GET` of one file of a stored result.
    fn get_result(&self, name: &str, file: &str) -> Response {
        let Some(dir) = self.result_dir(name) else {
            return error(400, "bad_result");
        };
        if !RESULT_FILES.contains(&file) {
            return error(400, "bad_result_file");
        }
        let path = dir.join(file);
        let opened = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|meta| meta.file_type().is_file())
            .and_then(|_| File::open(&path).ok())
            .and_then(|file| file.metadata().ok().map(|meta| (file, meta.len())));
        match opened {
            Some((file, len)) => Response {
                status: 200,
                headers: Vec::new(),
                body: Body::File {
                    file,
                    offset: 0,
                    len,
                },
            }
            .header("Content-Type", "application/octet-stream"),
            None => error(404, "not_found"),
        }
    }

    /// `DELETE` of a stored result's directory (the integrator judged it).
    fn delete_result(&self, name: &str) -> Response {
        let Some(dir) = self.result_dir(name) else {
            return error(400, "bad_result");
        };
        let removed = match std::fs::symlink_metadata(&dir) {
            Err(why) if why.kind() == io::ErrorKind::NotFound => return error(404, "not_found"),
            Err(why) => Err(why),
            // Never followed: a link in the spool goes, not what it names.
            Ok(meta) if !meta.file_type().is_dir() => std::fs::remove_file(&dir),
            Ok(_) => std::fs::remove_dir_all(&dir),
        };
        match removed {
            Ok(()) => json(200, &serde_json::json!({"ok": true})),
            Err(why) if why.kind() == io::ErrorKind::NotFound => error(404, "not_found"),
            Err(why) => self.fault("delete", &why),
        }
    }

    /// `<results>/<job>.<epoch>` of a checked `<job>.<epoch>`: a job id as
    /// the nodes' routes take it, a canonical decimal epoch.
    fn result_dir(&self, name: &str) -> Option<PathBuf> {
        let (job, epoch) = name.rsplit_once('.')?;
        let epoch_value = parse_decimal(epoch).ok()?;
        (is_job_id(job) && is_job_id(name))
            .then(|| results::result_dir(&self.results, job, epoch_value))
    }

    fn fault(&self, what: &str, why: &io::Error) -> Response {
        eprintln!(
            "spawn-node-gateway: admin: {what} under {}: {why}",
            self.artifacts.display()
        );
        error(503, "io")
    }
}

/// `len` bytes of `body` into `path` (created anew), hashed as written and
/// synced: their hex SHA-256, or `None` when the body ended short.
fn stream(path: &Path, body: &mut impl io::Read, len: u64) -> io::Result<Option<String>> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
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

    fn malformed(&mut self, _peer: IpAddr) -> Response {
        error(400, "bad_request")
    }
}

/// Serve the bridge on `listener`, which must be bound to a loopback
/// address (refused otherwise, whatever the configuration said).
pub fn spawn(listener: TcpListener, admin: &Arc<Admin>) -> io::Result<http::Server> {
    spawn_with(listener, admin, http::Timeouts::default())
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
    http::spawn(listener, WORKERS, timeouts, || Worker(Arc::clone(admin)))
}

/// Whether a request target of the nodes' listener names an admin route:
/// those are never served there.
pub fn is_internal(target: &str) -> bool {
    target.starts_with(PREFIX) || target == PREFIX.trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_token_file_is_private_regular_and_trimmed() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "spawn-node-gateway-admin-token-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token");
        let secret = "tok-0123456789abcdef-secret";
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(AdminToken::load(&path).unwrap().matches(secret.as_bytes()));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let open = AdminToken::load(&path).unwrap_err();
        assert!(open.contains("mode"), "{open}");
        assert!(!open.contains(secret), "never the token");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(AdminToken::load(&path).is_ok());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "\n").unwrap();
        assert!(AdminToken::load(&path).is_err(), "empty");
        std::fs::write(&path, "too-short\n").unwrap();
        assert!(AdminToken::load(&path).is_err(), "under 16 bytes");

        let link = dir.join("link");
        std::fs::write(&path, format!("{secret}\n")).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(AdminToken::load(&link).is_err(), "a symlink");
        assert!(AdminToken::load(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn result_names_are_one_job_and_a_canonical_epoch() {
        let admin = Admin::new(
            PathBuf::from("/a"),
            PathBuf::from("/r"),
            AdminToken::new("0123456789abcdef").unwrap(),
        );
        assert_eq!(
            admin.result_dir("gate-1.3"),
            Some(PathBuf::from("/r/gate-1.3"))
        );
        assert_eq!(
            admin.result_dir("gate.v2-x.12"),
            Some(PathBuf::from("/r/gate.v2-x.12"))
        );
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
            assert_eq!(admin.result_dir(bad), None, "{bad}");
        }
        assert!(is_internal("/internal/v1/results/x.1/log"));
        assert!(is_internal("/internal"));
        assert!(!is_internal("/internalx"));
        assert!(!is_internal("/node/v1/heartbeat"));
    }
}
