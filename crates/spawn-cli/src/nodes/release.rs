//! `spawn node release <tag> [--dir <path>] [--build-sha <sha>]` and
//! `spawn node release off` — the owner side of Issue #350's control plane.
//!
//! Publishing a fleet release is a staged, last-write-ledger operation:
//!
//! 1. The release directory holds `SHA256SUMS` (standard `sha256sum`
//!    lines) and the `spawn-node-<os>-<arch>` binaries
//!    (`spawn-node-linux-amd64`, `spawn-node-linux-arm64`,
//!    `spawn-node-darwin-arm64`). Every manifest line is parsed strictly;
//!    the node binaries that have an exact manifest entry are hashed and
//!    checked against the manifest. An absent manifest entry skips that
//!    platform (its file is never staged), exactly as for the Linux arm64
//!    asset.
//! 2. Each verified binary is staged content-addressed under
//!    `SPAWN_NODE_ARTIFACTS/sha256/<2-hex shard>/<64-hex>` via a same-dir
//!    temp file, `fsync`, atomic `rename` and a directory fsync; an
//!    existing correct blob is reused (republish is idempotent), a symlink
//!    or a digest mismatch is refused.
//! 3. The release build SHA is resolved in the mandated order:
//!    `--build-sha`, then `<dir>/RELEASE.json` (`build_sha`), then
//!    parsing `spawn-node-linux-amd64 version` (its last 7..=64
//!    lowercase-hex token; the real output is
//!    `spawn-node 0.1.7 5a578ace…<40 hex>`).
//! 4. The `spawn_node_release` row is written LAST through the owner-only
//!    `spawn_node_set_release` RPC, so any staging/verification failure
//!    leaves the previous release (or no release) active. `off` calls the
//!    owner-only clear; the monotonic seq survives and stale rollback
//!    blocks can never halt a later release.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use spawn_postgres::{NodeRelease, PostgresStore};

use super::USAGE;
use super::rollout::is_lower_hex_sha;
use crate::open_store;

/// `O_NOFOLLOW` as a raw `OpenOptions` flag via the workspace's rustix
/// (the same idiom as `cost/sessions.rs`); `custom_flags` takes `i32`.
#[cfg(unix)]
fn nofollow_flags() -> i32 {
    (rustix::fs::OFlags::NOFOLLOW).bits().cast_signed()
}

/// Flags for opening a small owner-authored manifest (`SHA256SUMS`,
/// `RELEASE.json`): `O_NOFOLLOW` plus `O_NONBLOCK` (issue #467). A hostile
/// FIFO at the manifest path makes a plain `O_RDONLY` open block until a
/// writer appears — and this read runs while `.release-gc.lock` is held, so
/// the whole release/GC serialization could stall. `O_NONBLOCK` makes the
/// FIFO open succeed at once (read-only non-blocking FIFO open returns), and
/// the subsequent `fstat` regular-file check rejects it immediately. Regular
/// files are unaffected by `O_NONBLOCK`.
#[cfg(unix)]
fn manifest_open_flags() -> i32 {
    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed()
}

/// The spawn-node release binaries and their canonical platform keys
/// (thinkseek/spawn-node `scripts/build-release.sh` asset names). Only the
/// Linux amd64 blob is ever executed here (the `version` build-SHA
/// fallback); the arm64 and darwin blobs are staged and published as
/// assets but never run on the Linux owner host.
const NODE_BINARIES: &[(&str, &str)] = &[
    ("spawn-node-linux-amd64", "linux/amd64"),
    ("spawn-node-linux-arm64", "linux/arm64"),
    ("spawn-node-darwin-arm64", "darwin/arm64"),
];

const ARTIFACTS_ENV: &str = "SPAWN_NODE_ARTIFACTS";
const RSI_DIR_ENV: &str = "SPAWN_RSI_DIR";
const DEFAULT_RSI_REL: &str = ".local/share/spawn-rsi";
const ARTIFACTS_DIRNAME: &str = "node-artifacts";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The parsed `spawn node release` invocation.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReleaseArgs {
    /// `spawn node release off`.
    Off,
    /// `spawn node release <tag> [--dir <dir>] [--build-sha <sha>]`.
    Publish {
        tag: String,
        dir: Option<String>,
        build_sha: Option<String>,
    },
}

/// Parse the words after `spawn node release`.
pub(super) fn parse_release_args(words: &[String]) -> Result<ReleaseArgs, String> {
    let Some((first, rest)) = words.split_first() else {
        return Err(USAGE.to_string());
    };
    if first == "off" {
        if let Some(extra) = rest.first() {
            return Err(format!("unexpected argument {extra}\n{USAGE}"));
        }
        return Ok(ReleaseArgs::Off);
    }
    if first.starts_with('-') {
        return Err(format!(
            "expected a release tag or `off`, got {first:?}\n{USAGE}"
        ));
    }
    if !valid_tag(first) {
        return Err(format!(
            "release tag {first:?} must be 1..=64 letters, digits, dots, dashes or \
             underscores, with one optional leading `v`\n{USAGE}"
        ));
    }
    let tag = first.clone();
    let mut dir = None;
    let mut build_sha = None;
    let mut iter = rest.iter();
    while let Some(flag) = iter.next() {
        let value = iter
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        let slot = match flag.as_str() {
            "--dir" => &mut dir,
            "--build-sha" => &mut build_sha,
            _ => return Err(format!("unexpected argument {flag}\n{USAGE}")),
        };
        if slot.replace(value.clone()).is_some() {
            return Err(format!("{flag} given twice\n{USAGE}"));
        }
    }
    if let Some(sha) = &build_sha {
        validate_build_sha(sha)?;
    }
    Ok(ReleaseArgs::Publish {
        tag,
        dir,
        build_sha,
    })
}

/// Tag rule mirroring `spawn_node_set_release`'s check
/// (`^v?[A-Za-z0-9._-]{1,64}$` with the body 1..=64).
pub(super) fn valid_tag(tag: &str) -> bool {
    let body = tag.strip_prefix('v').unwrap_or(tag);
    (1..=64).contains(&body.len())
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Build SHA rule: 7..=64 lowercase hex, as the ledger and protocol require.
pub(super) fn validate_build_sha(sha: &str) -> Result<(), String> {
    if is_lower_hex_sha(sha) {
        Ok(())
    } else {
        Err(format!("build SHA {sha:?} must be 7..=64 lowercase hex"))
    }
}

/// Parse a `sha256sum` manifest into `file name -> lowercase 64-hex digest`.
/// Blank lines are skipped; every other line must have the standard
/// `<64 hex> <space>[*]<name>` shape.
pub(super) fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut entries = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let line_no = index + 1;
        let bytes = line.as_bytes();
        if bytes.len() < 66 {
            return Err(format!("SHA256SUMS line {line_no} is too short: {line:?}"));
        }
        let digest = std::str::from_utf8(&bytes[..64])
            .map_err(|_| format!("SHA256SUMS line {line_no} has a non-ASCII digest"))?;
        if !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("SHA256SUMS line {line_no} has a non-hex digest"));
        }
        if bytes[64] != b' ' || !matches!(bytes[65], b' ' | b'*') {
            return Err(format!(
                "SHA256SUMS line {line_no} lacks the sha256sum separator: {line:?}"
            ));
        }
        let name = &line[66..];
        if name.is_empty() {
            return Err(format!("SHA256SUMS line {line_no} has an empty file name"));
        }
        let digest = digest.to_ascii_lowercase();
        if entries.insert(name.to_string(), digest).is_some() {
            return Err(format!("SHA256SUMS line {line_no} duplicates {name:?}"));
        }
    }
    if entries.is_empty() {
        return Err("SHA256SUMS has no checksum entries".to_string());
    }
    Ok(entries)
}

/// Accept ONLY the exact canonical manifest name (`spawn-node-linux-amd64`)
/// or its explicit `./`-prefixed form. Any other manifest key that merely
/// ends with `/<canonical>` (an absolute path, a `../` traversal, a nested
/// path, or a backslash-shaped name) is rejected outright: suffix matching
/// would let a hostile `SHA256SUMS` point staging at an arbitrary file.
/// Returns the manifest name and digest borrowed from `sums`.
fn strict_manifest_entry<'a>(
    sums: &'a BTreeMap<String, String>,
    canonical: &str,
) -> Result<Option<(&'a str, &'a str)>, String> {
    let dotted = format!("./{canonical}");
    let suffix = format!("/{canonical}");
    let backslash = format!("\\{canonical}");
    // Validate the WHOLE manifest key set before resolving this canonical:
    // a hostile sibling (e.g. `../spawn-node-linux-amd64` next to the exact
    // key) must fail the publish even though the exact entry is present.
    // The two accepted spellings of THIS canonical are exempt from the
    // suffix predicate because `./<canonical>` itself ends with `/<canonical>`.
    for name in sums.keys() {
        if name.as_str() == canonical || name.as_str() == dotted {
            continue;
        }
        if name.ends_with(&suffix)
            || name.ends_with(&backslash)
            || name.contains("..")
            || name.starts_with('/')
            || name.contains('\\')
        {
            return Err(format!(
                "SHA256SUMS entry {name:?} for {canonical} is not the exact file name \
                 (only {canonical:?} or ./{canonical:?} is accepted; paths, traversal \
                 and backslashes are refused)"
            ));
        }
    }
    if let Some((name, digest)) = sums.get_key_value(canonical) {
        return Ok(Some((name.as_str(), digest.as_str())));
    }
    if let Some((name, digest)) = sums.get_key_value(&dotted) {
        return Ok(Some((name.as_str(), digest.as_str())));
    }
    Ok(None)
}

/// Verify that `path` is a real (non-symlink) directory and that EVERY
/// component from the filesystem root down to `path` is a real directory
/// (no symlink anywhere along the chain). `symlink_metadata` on each
/// component is the TOCTOU-safe check; the final `canonicalize` is a
/// defense-in-depth equality pin.
fn ensure_real_dir(path: &Path, label: &str) -> Result<PathBuf, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|error| format!("stat {label} {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{label} {} is a symlink; symlinked release/artifact directories are refused",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{label} {} is not a directory", path.display()));
    }
    // Walk every ancestor component with symlink_metadata. A relative path
    // is walked from the process cwd so `./release` checks `$CWD/release`,
    // not `/release`; an absolute path starts at `/` (the RootDir component
    // below resets it anyway).
    let mut current = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().map_err(|error| format!("current directory: {error}"))?
    };
    for component in path.components() {
        match component {
            std::path::Component::RootDir => {
                current = PathBuf::from("/");
            }
            std::path::Component::Prefix(_) => {
                return Err(format!(
                    "{label} path {} contains a Windows prefix component; only POSIX paths are accepted",
                    path.display()
                ));
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                current.pop();
            }
            std::path::Component::Normal(part) => {
                current.push(part);
                let part_meta = fs::symlink_metadata(&current).map_err(|error| {
                    format!("stat path component {}: {error}", current.display())
                })?;
                if part_meta.file_type().is_symlink() {
                    return Err(format!(
                        "{label} path component {} is a symlink; symlinks along the path are refused",
                        current.display()
                    ));
                }
                if !part_meta.is_dir() {
                    return Err(format!(
                        "{label} path component {} is not a directory",
                        current.display()
                    ));
                }
            }
        }
    }
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("canonicalize {label} {}: {error}", path.display()))?;
    if canonical != path {
        // A relative `path` (e.g. `./release`) legitimately canonicalizes;
        // compare the resolved absolute form instead.
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| format!("current directory: {error}"))?
                .join(path)
        };
        let absolute = fs::canonicalize(&absolute)
            .map_err(|error| format!("canonicalize {label} {}: {error}", absolute.display()))?;
        if canonical != absolute {
            return Err(format!(
                "{label} {} resolves through an unexpected path {}",
                path.display(),
                canonical.display()
            ));
        }
    }
    Ok(path.to_path_buf())
}

/// Open `path` for reading with `O_NOFOLLOW` and require a regular file;
/// returns the open file (callers hash via the fd so a swapped path cannot
/// redirect the read).
fn open_regular_no_follow(path: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nofollow_flags())
        .open(path)
        .map_err(|error| format!("open {} with O_NOFOLLOW: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("fstat {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{} is not a regular non-symlink file",
            path.display()
        ));
    }
    Ok(file)
}

/// Read a small owner-authored manifest (`SHA256SUMS`, `RELEASE.json`)
/// through an `O_NOFOLLOW|O_NONBLOCK` fd and require a regular file. A
/// missing path yields `Ok(None)` so callers keep their existing fallback
/// semantics; a symlink or a non-regular final component (including a hostile
/// FIFO that would otherwise block the open while `.release-gc.lock` is held)
/// is a hard error returned immediately. Deep directory components are covered
/// by the release-dir containment walk; the explicit openat2 directory-fd
/// refactor is out of scope for R3.
fn read_manifest_no_follow(path: &Path) -> Result<Option<String>, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(manifest_open_flags())
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("open {} with O_NOFOLLOW: {error}", path.display()));
        }
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("fstat {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{} is not a regular non-symlink manifest",
            path.display()
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("read {}: {error}", path.display()))?;
    Ok(Some(text))
}

/// R3 P2: validate the shape of `RELEASE.json`. The publisher only reads the
/// flat `build_sha` field, but the manifest is owner-authored and travels
/// with the release directory; reject any object key containing `/`
/// (recursively, including inside arrays) so a hostile or confused manifest
/// cannot smuggle path-shaped sibling keys that later tooling might resolve
/// relative to the release dir.
fn validate_release_json_keys(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key.contains('/') {
                    return Err(format!(
                        "RELEASE.json key {key:?} must not contain '/' (manifest keys are flat)"
                    ));
                }
                validate_release_json_keys(child)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                validate_release_json_keys(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Hash an already-open file by reading it from offset 0.
fn hash_open_file(file: &mut fs::File) -> Result<String, String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|error| format!("seek hash input: {error}"))?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let read = file
            .read(&mut chunk)
            .map_err(|error| format!("read hash input: {error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

/// Create a unique temp file inside `shard_dir` with `create_new(true)`
/// (fails if the name exists) plus `O_NOFOLLOW`; retries with fresh
/// random-ish suffixes on the astronomically unlikely name collision.
fn create_temp_blob(shard_dir: &Path, hex: &str) -> Result<(PathBuf, fs::File), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut last_error = None;
    for attempt in 0..16u32 {
        let tmp_path = shard_dir.join(format!(
            ".{hex}.tmp-{}-{n}-{nanos:x}-{attempt}",
            std::process::id()
        ));
        let opened = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(nofollow_flags())
            .open(&tmp_path);
        match opened {
            Ok(file) => return Ok((tmp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => {
                return Err(format!("create temp blob {}: {error}", tmp_path.display()));
            }
        }
    }
    Err(format!(
        "could not create a unique temp blob under {} after 16 attempts: {:?}",
        shard_dir.display(),
        last_error
    ))
}

/// Ensure a staged CAS blob is owner-executable via an `O_NOFOLLOW` fd
/// (the verified amd64 binary is later executed for the version fallback).
fn ensure_executable_no_follow(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let file = open_regular_no_follow(path)?;
    let mode = file
        .metadata()
        .map_err(|error| format!("fstat {}: {error}", path.display()))?
        .permissions()
        .mode();
    file.set_permissions(fs::Permissions::from_mode(mode | 0o100))
        .map_err(|error| format!("chmod +x {}: {error}", path.display()))?;
    Ok(())
}

/// The artifact content store root: `SPAWN_NODE_ARTIFACTS`, else
/// `$SPAWN_RSI_DIR/node-artifacts`, else `~/.local/share/spawn-rsi/node-artifacts`
/// (the same default `spawn gc` uses).
fn resolve_artifacts_dir() -> Result<PathBuf, String> {
    if let Some(raw) = crate::config::env_value(ARTIFACTS_ENV) {
        let path = PathBuf::from(raw.trim());
        if !path.is_absolute() {
            return Err(format!(
                "{ARTIFACTS_ENV} must be an absolute path: {}",
                path.display()
            ));
        }
        return Ok(path);
    }
    if let Some(raw) = crate::config::env_value(RSI_DIR_ENV) {
        let path = PathBuf::from(raw.trim());
        if !path.is_absolute() {
            return Err(format!(
                "{RSI_DIR_ENV} must be an absolute path: {}",
                path.display()
            ));
        }
        return Ok(path.join(ARTIFACTS_DIRNAME));
    }
    let home = crate::config::home_dir()
        .ok_or_else(|| format!("HOME or {ARTIFACTS_ENV} is required to stage release artifacts"))?;
    Ok(home.join(DEFAULT_RSI_REL).join(ARTIFACTS_DIRNAME))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Pin the CAS root and its `sha256/<shard>` directory as real directories
/// (never symlinks), creating them if absent.
fn ensure_cas_shard(artifacts_root: &Path, shard: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(artifacts_root).map_err(|error| {
        format!(
            "create artifacts root {}: {error}",
            artifacts_root.display()
        )
    })?;
    ensure_real_dir(artifacts_root, "artifacts root")?;
    let algo_dir = artifacts_root.join("sha256");
    fs::create_dir_all(&algo_dir)
        .map_err(|error| format!("create {}: {error}", algo_dir.display()))?;
    ensure_real_dir(&algo_dir, "CAS sha256 directory")?;
    let shard_dir = algo_dir.join(shard);
    fs::create_dir_all(&shard_dir)
        .map_err(|error| format!("create {}: {error}", shard_dir.display()))?;
    ensure_real_dir(&shard_dir, "CAS shard directory")?;
    Ok(shard_dir)
}

/// Stream the verified source into the unique temp blob, fsync it, and
/// preserve the source permission bits (clamped to the low 9 bits so
/// setuid/setgid/sticky can never be carried into the CAS).
fn copy_and_finalize_temp(
    source_file: &mut fs::File,
    tmp_file: &mut fs::File,
    source_mode: u32,
    tmp_path: &Path,
    source: &Path,
) -> Result<(), String> {
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let read = source_file
            .read(&mut chunk)
            .map_err(|error| format!("read release binary {}: {error}", source.display()))?;
        if read == 0 {
            break;
        }
        tmp_file
            .write_all(&chunk[..read])
            .map_err(|error| format!("write {}: {error}", tmp_path.display()))?;
    }
    tmp_file
        .sync_all()
        .map_err(|error| format!("sync {}: {error}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        tmp_file
            .set_permissions(fs::Permissions::from_mode(source_mode & 0o777))
            .map_err(|error| format!("chmod {}: {error}", tmp_path.display()))?;
    }
    Ok(())
}

/// Atomically stage `source` as `sha256/<hex[..2]>/<hex>` under
/// `artifacts_root`, verifying the content hash equals `hex`. Returns the
/// blob path. An existing correct blob is reused and its mtime is refreshed
/// to now (P1#5: a reused expired blob must not be reaped by a concurrent GC
/// snapshot); a symlink or a wrong hash is an error. `source_mode` preserves
/// the source file's permission bits (notably the executable bit).
fn stage_blob(
    artifacts_root: &Path,
    hex: &str,
    source: &Path,
    source_mode: u32,
) -> Result<PathBuf, String> {
    if !is_lower_hex_sha(hex) || hex.len() != 64 {
        return Err(format!("CAS digest must be sha256:<64 hex>, got {hex:?}"));
    }
    let shard_dir = ensure_cas_shard(artifacts_root, &hex[..2])?;
    let blob_path = shard_dir.join(hex);

    if let Ok(meta) = fs::symlink_metadata(&blob_path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink CAS blob {}", blob_path.display()));
        }
        if !meta.is_file() {
            return Err(format!(
                "CAS path {} is not a regular file",
                blob_path.display()
            ));
        }
        // Hash through an O_NOFOLLOW fd so a concurrent swap cannot redirect.
        let mut blob = open_regular_no_follow(&blob_path)?;
        let actual = hash_open_file(&mut blob)?;
        if actual != hex {
            return Err(format!(
                "existing CAS blob {} has digest {actual}, expected {hex}",
                blob_path.display()
            ));
        }
        // P1#5: reuse refreshes the mtime atomically via the open fd
        // (futimens), before the caller writes the ledger. GC's
        // re-stat-before-unlink age gate then sees a fresh blob.
        blob.set_modified(SystemTime::now())
            .map_err(|error| format!("touch reused CAS blob {}: {error}", blob_path.display()))?;
        return Ok(blob_path);
    }

    // Read the source through O_NOFOLLOW and hash the bytes as they stream.
    let mut source_file = open_regular_no_follow(source)?;
    let actual = hash_open_file(&mut source_file)?;
    if actual != hex {
        return Err(format!(
            "{} SHA-256 {actual} does not match the SHA256SUMS digest {hex}",
            source.display()
        ));
    }
    source_file
        .seek(SeekFrom::Start(0))
        .map_err(|error| format!("rewind release binary {}: {error}", source.display()))?;

    let (tmp_path, mut tmp_file) = create_temp_blob(&shard_dir, hex)?;
    if let Err(error) = copy_and_finalize_temp(
        &mut source_file,
        &mut tmp_file,
        source_mode,
        &tmp_path,
        source,
    ) {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    // Re-hash the temp file through its fd before the atomic publish.
    let staged_hash = hash_open_file(&mut tmp_file)?;
    if staged_hash != hex {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "staged temp {} has digest {staged_hash}, expected {hex}",
            tmp_path.display()
        ));
    }
    drop(tmp_file);
    fs::rename(&tmp_path, &blob_path).map_err(|error| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "rename {} -> {}: {error}",
            tmp_path.display(),
            blob_path.display()
        )
    })?;
    fsync_dir(&shard_dir)?;
    Ok(blob_path)
}

/// fsync a directory so the rename is durable (Unix; no-op elsewhere).
fn fsync_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let file = fs::File::open(dir)
            .map_err(|error| format!("open dir {} for fsync: {error}", dir.display()))?;
        file.sync_all()
            .map_err(|error| format!("fsync dir {}: {error}", dir.display()))?;
    }
    Ok(())
}

/// Result of verifying and staging a release directory: the ledger asset
/// map plus the CAS path of the verified amd64 binary (when present), which
/// is the ONLY binary allowed to run for the `version` build-SHA fallback.
#[derive(Debug)]
pub(super) struct PreparedRelease {
    pub assets: BTreeMap<String, String>,
    pub amd64_staged: Option<PathBuf>,
}

/// Verify the release directory containment and every manifest digest, then
/// stage all node binaries with an exact manifest entry into the CAS
/// (Linux amd64/arm64 and darwin arm64). This runs BEFORE any `version`
/// execution and BEFORE the ledger write, so an unverified or
/// path-traversing manifest can never cause a planted binary to run or an
/// armed ledger to point at bad assets.
pub(super) fn prepare_release(
    dir: &Path,
    sums: &BTreeMap<String, String>,
    artifacts_root: &Path,
) -> Result<PreparedRelease, String> {
    let real_dir = ensure_real_dir(dir, "release directory")?;
    // Pin the CAS root before any staging creates shards beneath it.
    fs::create_dir_all(artifacts_root).map_err(|error| {
        format!(
            "create artifacts root {}: {error}",
            artifacts_root.display()
        )
    })?;
    ensure_real_dir(artifacts_root, "artifacts root")?;

    let mut assets = BTreeMap::new();
    let mut amd64_staged = None;
    for (canonical, platform) in NODE_BINARIES {
        let Some((entry_name, digest)) = strict_manifest_entry(sums, canonical)? else {
            continue;
        };
        // The strict grammar guarantees entry_name is exactly the canonical
        // name or `./<canonical>`; join and re-check the final component and
        // every parent for symlinks.
        let source = real_dir.join(entry_name);
        let source_meta = fs::symlink_metadata(&source)
            .map_err(|error| format!("stat release binary {}: {error}", source.display()))?;
        if source_meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink release binary {}",
                source.display()
            ));
        }
        if !source_meta.is_file() {
            return Err(format!(
                "release binary {} is not a regular file",
                source.display()
            ));
        }
        // Component-wise walk of the joined path (covers a symlinked
        // release subdirectory even though the manifest name is bare).
        ensure_real_dir(
            source.parent().unwrap_or(real_dir.as_path()),
            "release binary directory",
        )?;
        let source_mode = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                source_meta.permissions().mode()
            }
            #[cfg(not(unix))]
            {
                0o644
            }
        };
        let staged = stage_blob(artifacts_root, digest, &source, source_mode)?;
        if *canonical == "spawn-node-linux-amd64" {
            // The version fallback executes this exact verified CAS blob;
            // make it executable through the O_NOFOLLOW fd.
            ensure_executable_no_follow(&staged)?;
            amd64_staged = Some(staged);
        }
        assets.insert((*platform).to_string(), format!("sha256:{digest}"));
    }
    if assets.is_empty() {
        return Err(format!(
            "no spawn-node binary with an exact SHA256SUMS entry under {} \
             (expected spawn-node-linux-amd64, spawn-node-linux-arm64 \
             and/or spawn-node-darwin-arm64)",
            real_dir.display()
        ));
    }
    Ok(PreparedRelease {
        assets,
        amd64_staged,
    })
}

/// Parse the build SHA from `spawn-node-linux-amd64 version` stdout: the
/// longest whitespace token that is 7..=64 lowercase hex (the real line is
/// `spawn-node <version> <40-hex commit>`).
pub(super) fn parse_version_build_sha(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .split_whitespace()
        .filter(|token| is_lower_hex_sha(token))
        .map(str::to_string)
        .max_by_key(String::len)
}

/// Resolve the release build SHA in the mandated order: explicit flag,
/// `<dir>/RELEASE.json` (`build_sha`), then the VERIFIED STAGED amd64 CAS
/// blob's `version` output. The source-tree binary is never executed before
/// digest verification and staging (P1#4).
fn resolve_build_sha(
    dir: &Path,
    explicit: Option<&str>,
    staged_amd64: Option<&Path>,
) -> Result<String, String> {
    if let Some(sha) = explicit {
        validate_build_sha(sha)?;
        return Ok(sha.to_string());
    }
    let json_path = dir.join("RELEASE.json");
    // R3 P2: read RELEASE.json through O_NOFOLLOW and reject path-shaped
    // sibling keys before trusting `build_sha`.
    if let Some(raw) = read_manifest_no_follow(&json_path)? {
        let value: Value = serde_json::from_str(&raw)
            .map_err(|error| format!("{} is not valid JSON: {error}", json_path.display()))?;
        validate_release_json_keys(&value)?;
        let sha = value
            .get("build_sha")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{} has no string \"build_sha\"", json_path.display()))?;
        validate_build_sha(sha)?;
        return Ok(sha.to_string());
    }
    let staged = staged_amd64.ok_or_else(|| {
        format!(
            "no verified staged spawn-node-linux-amd64 blob to run `version`; pass --build-sha \
             <sha> or provide RELEASE.json in {}",
            dir.display()
        )
    })?;
    read_staged_version_build_sha(staged)
}

/// Run the verified staged CAS amd64 blob `version` and parse its commit SHA.
fn read_staged_version_build_sha(binary: &Path) -> Result<String, String> {
    let output = Command::new(binary)
        .arg("version")
        .output()
        .map_err(|error| {
            format!(
                "run verified staged binary {} version: {error} (pass --build-sha <sha> to name the release commit)",
                binary.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "{} version exited {}: {}",
            binary.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_version_build_sha(&output.stdout).ok_or_else(|| {
        format!(
            "could not parse a 7..=64 lowercase hex build SHA from `{} version`; pass --build-sha",
            binary.display()
        )
    })
}

/// Verify + stage the release directory FIRST (digest and containment checks,
/// CAS staging, and the verified staged `version` fallback), then write the
/// ledger row LAST. Any staging/verification/execution failure leaves the
/// previous release active.
pub(super) fn publish_release(
    store: &PostgresStore,
    tag: &str,
    dir: &Path,
    build_sha: Option<&str>,
    artifacts_root: &Path,
) -> Result<NodeRelease, String> {
    if !valid_tag(tag) {
        return Err(format!("invalid release tag {tag:?}"));
    }
    let real_dir = ensure_real_dir(dir, "release directory")?;
    let sums_path = real_dir.join("SHA256SUMS");
    // R3 P2: open the manifest through O_NOFOLLOW so a symlinked
    // SHA256SUMS cannot redirect the strict parse.
    let sums_text = read_manifest_no_follow(&sums_path)?
        .ok_or_else(|| format!("missing {}", sums_path.display()))?;
    let sums = parse_sha256sums(&sums_text)?;
    // P1#3/P1#4/P1#5: strict containment + digest verification + CAS
    // staging (with reuse mtime refresh) all happen before any execution or
    // ledger write.
    let prepared = prepare_release(&real_dir, &sums, artifacts_root)?;
    let sha = resolve_build_sha(&real_dir, build_sha, prepared.amd64_staged.as_deref())?;
    store
        .set_node_release(tag, &sha, &prepared.assets)
        .map_err(|error| error.to_string())
}

/// `spawn node release ...`.
pub(super) fn release_command(words: &[String]) -> Result<i32, String> {
    match parse_release_args(words)? {
        ReleaseArgs::Off => {
            let store = open_store()?;
            match store
                .clear_node_release()
                .map_err(|error| error.to_string())?
            {
                Some(seq) => println!(
                    "node release: disarmed active release seq {seq} (no release is offered; \
                     the monotonic sequence is not reset)"
                ),
                None => println!("node release: already off (no active release row)"),
            }
            Ok(0)
        }
        ReleaseArgs::Publish {
            tag,
            dir,
            build_sha,
        } => {
            let dir_path = match dir {
                Some(path) => PathBuf::from(path),
                None => std::env::current_dir()
                    .map_err(|error| format!("current working directory: {error}"))?,
            };
            let artifacts_root = resolve_artifacts_dir()?;
            // R3 P1#2: serialize the CAS reuse/presence check + staging and
            // the `spawn_node_set_release` ledger commit against `spawn gc`
            // blob pruning. The dedicated `.release-gc.lock` flock is taken
            // BEFORE opening Postgres — the same file-lock -> DB order the GC
            // path uses in `gc::standard_sweeps` — so the two paths cannot
            // deadlock. The guard is held across `publish_release` (the
            // ledger write is its last step) and released at this arm's end.
            let _release_gc_lock = crate::gc::acquire_release_gc_lock(&artifacts_root)?;
            let store = open_store()?;
            let release = publish_release(
                &store,
                &tag,
                &dir_path,
                build_sha.as_deref(),
                &artifacts_root,
            )?;
            println!(
                "node release {} armed (seq {}, build {})",
                release.tag, release.seq, release.build_sha
            );
            for (platform, digest) in &release.assets {
                println!("  {platform:<12} {digest}");
            }
            println!(
                "the gateway offers this release to matching nodes one at a time; \
                 `spawn node release off` disarms it"
            );
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]

    use std::sync::Arc;
    use std::thread;

    use super::*;
    use spawn_postgres::ActiveRemoteJobRefs;
    use spawn_postgres::testing::TestSchema;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "pr350-node-rel-{label}-{}-{nanos}-{}",
                std::process::id(),
                TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).expect("mkdir");
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }
    fn sha256_hex(b: &[u8]) -> String {
        hex_encode(&Sha256::digest(b))
    }

    #[cfg(unix)]
    fn write_bin(p: &Path, b: &[u8], mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(p, b).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn pg_store(schema: &TestSchema) -> PostgresStore {
        PostgresStore::connect_in_schema_with_options(
            schema.url(),
            schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("pg")
    }

    fn assert_blob_intact(blob: &Path, hex: &str) {
        assert!(blob.is_file(), "missing {}", blob.display());
        let mut f = open_regular_no_follow(blob).expect("open nofollow");
        assert_eq!(hash_open_file(&mut f).expect("hash"), hex);
    }

    #[test]
    fn release_cli_parsers_manifest_hardening_and_path_guards_matrix() {
        // 1. Relative & `./` dir walk.
        let rel_name = PathBuf::from(format!(
            ".pr350-rel-cwd-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&rel_name).unwrap();
        assert_eq!(ensure_real_dir(&rel_name, "rel").unwrap(), rel_name);
        let dotted = PathBuf::from(".").join(&rel_name);
        assert_eq!(ensure_real_dir(&dotted, "dot").unwrap(), dotted);
        let _ = fs::remove_dir_all(&rel_name);

        // 2. CLI args, tag rules, SHA256SUMS, version output, strict_manifest_entry, RELEASE.json keys.
        assert_eq!(parse_release_args(&words("off")).unwrap(), ReleaseArgs::Off);
        assert_eq!(
            parse_release_args(&words("1.2.3 --build-sha abc1234 --dir /tmp/x")).unwrap(),
            ReleaseArgs::Publish {
                tag: "1.2.3".into(),
                dir: Some("/tmp/x".into()),
                build_sha: Some("abc1234".into())
            }
        );
        for bad in [
            "",
            "off extra",
            "--help",
            "bad tag!",
            "v0.7.0 --dir",
            "v0.7.0 --what x",
            "v0.7.0 --dir /a --dir /b",
            "v0.7.0 --build-sha short",
            "v0.7.0 --build-sha 0123456789ABCDEF0123456789ABCDEF01234567",
        ] {
            assert!(parse_release_args(&words(bad)).is_err(), "{bad:?}");
        }
        for ok in [
            "v0.1.7",
            "0.1.7",
            "v1",
            "v-",
            "release-2026.12.02_rc1",
            &format!("v{}", "a".repeat(64)),
        ] {
            assert!(valid_tag(ok));
        }
        for bad in [
            "",
            "v",
            "bad tag",
            "v0.7.0!",
            "v/v1",
            &format!("v{}", "a".repeat(65)),
        ] {
            assert!(!valid_tag(bad));
        }

        let h = "a".repeat(64);
        let sums = parse_sha256sums(&format!(
            "{}  spawn-node-linux-amd64\n{} *spawn-node-linux-arm64\n",
            "A".repeat(64),
            "b".repeat(64)
        ))
        .unwrap();
        assert_eq!(
            (
                sums["spawn-node-linux-amd64"].as_str(),
                sums["spawn-node-linux-arm64"].as_str()
            ),
            (h.as_str(), "b".repeat(64).as_str())
        );
        for bad in [
            "not a manifest\n".into(),
            format!("{h} single\n"),
            format!("{}  a\n", "z".repeat(64)),
            format!("{h}  a\n{h}  a\n"),
            String::new(),
        ] {
            assert!(parse_sha256sums(&bad).is_err());
        }
        assert_eq!(
            parse_version_build_sha(b"spawn-node 0.1.0 5a578ace6ae29d9cde45d9826d029e0f713efd34\n")
                .as_deref(),
            Some("5a578ace6ae29d9cde45d9826d029e0f713efd34")
        );
        assert!(parse_version_build_sha(b"spawn-node 0.1.7\n").is_none());
    }

    #[test]
    fn release_manifest_hardening_and_nofollow_contract() {
        let h = "a".repeat(64);
        let can = "spawn-node-linux-amd64";
        assert_eq!(
            strict_manifest_entry(&BTreeMap::from([(format!("./{can}"), h.clone())]), can)
                .unwrap()
                .unwrap()
                .0,
            format!("./{can}")
        );
        assert!(
            strict_manifest_entry(&BTreeMap::new(), can)
                .unwrap()
                .is_none()
        );
        for hostile in [
            format!("../{can}"),
            format!("/opt/{can}"),
            format!("sub/{can}"),
            format!("..\\{can}"),
            format!("./../{can}"),
        ] {
            assert!(
                strict_manifest_entry(&BTreeMap::from([(hostile, h.clone())]), can)
                    .unwrap_err()
                    .contains("not the exact file name")
            );
        }
        assert!(
            strict_manifest_entry(
                &BTreeMap::from([(can.into(), h.clone()), (format!("../{can}"), h)]),
                can
            )
            .is_err()
        );

        validate_release_json_keys(&serde_json::json!({"build_sha": "0123456789abcdef0123456789abcdef01234567", "nested": {"flat": [1, true]}})).unwrap();
        for bad in [
            serde_json::json!({"../evil": 1}),
            serde_json::json!({"nested": {"a/b": 1}}),
            serde_json::json!({"a": [{"c/d": 3}]}),
        ] {
            assert!(
                validate_release_json_keys(&bad)
                    .unwrap_err()
                    .contains("must not contain '/'")
            );
        }

        // 3. `read_manifest_no_follow`: regular, missing, symlink refusal, and non-blocking FIFO refusal.
        let d = TempDir::new("manifest");
        let reg = d.path().join("SHA256SUMS");
        fs::write(&reg, format!("{}  {can}\n", "0".repeat(64))).unwrap();
        assert!(
            read_manifest_no_follow(&reg)
                .unwrap()
                .unwrap()
                .contains(can)
        );
        assert!(
            read_manifest_no_follow(&d.path().join("RELEASE.json"))
                .unwrap()
                .is_none()
        );
        let tgt = TempDir::new("mtgt");
        fs::write(tgt.path().join("R"), b"{}").unwrap();
        std::os::unix::fs::symlink(tgt.path().join("R"), d.path().join("RELEASE.json")).unwrap();
        let sym_err = read_manifest_no_follow(&d.path().join("RELEASE.json")).unwrap_err();
        assert!(sym_err.contains("O_NOFOLLOW") || sym_err.contains("not a regular"));
        let fifo = d.path().join("FIFO");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let fp = fifo.clone();
        thread::spawn(move || {
            let _ = tx.send(read_manifest_no_follow(&fp));
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("nonblock")
                .unwrap_err()
                .contains("not a regular")
        );
    }

    #[test]
    fn release_staging_modes_symlinks_exec_safety_and_build_sha_matrix() {
        use std::os::unix::fs::PermissionsExt as _;

        // 1. Multi-arch CAS staging (linux/amd64 0o744, linux/arm64, darwin/arm64 0o644), unlisted skipped, reuse touches mtime.
        let (rel, art) = (TempDir::new("multi"), TempDir::new("art-multi"));
        let (b_amd, b_arm, b_dar) = (b"amd64\n", b"arm64\n", b"darwin\n");
        let (h_amd, h_arm, h_dar) = (sha256_hex(b_amd), sha256_hex(b_arm), sha256_hex(b_dar));
        write_bin(&rel.path().join("spawn-node-linux-amd64"), b_amd, 0o644);
        write_bin(&rel.path().join("spawn-node-linux-arm64"), b_arm, 0o644);
        write_bin(&rel.path().join("spawn-node-darwin-arm64"), b_dar, 0o644);
        let sums = parse_sha256sums(&format!("{h_amd}  spawn-node-linux-amd64\n{h_arm}  spawn-node-linux-arm64\n{h_dar}  spawn-node-darwin-arm64\n")).unwrap();
        let prep = prepare_release(rel.path(), &sums, art.path()).unwrap();
        let amd_blob = art.path().join("sha256").join(&h_amd[..2]).join(&h_amd);
        let dar_blob = art.path().join("sha256").join(&h_dar[..2]).join(&h_dar);
        assert_eq!(prep.assets.len(), 3);
        assert_eq!(prep.amd64_staged.as_deref(), Some(amd_blob.as_path()));
        assert_blob_intact(&amd_blob, &h_amd);
        assert_blob_intact(&dar_blob, &h_dar);
        assert_eq!(
            fs::metadata(&amd_blob).unwrap().permissions().mode() & 0o777,
            0o744
        );
        assert_eq!(
            fs::metadata(&dar_blob).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert!(
            fs::read_dir(art.path().join("sha256").join(&h_amd[..2]))
                .unwrap()
                .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.'))
        );

        // Backdate amd64 blob 30d -> stage_blob reuse refreshes mtime.
        let old = SystemTime::now() - std::time::Duration::from_hours(720);
        fs::OpenOptions::new()
            .write(true)
            .open(&amd_blob)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let before = fs::metadata(&amd_blob).unwrap().modified().unwrap();
        assert_eq!(
            stage_blob(
                art.path(),
                &h_amd,
                &rel.path().join("spawn-node-linux-amd64"),
                0o755
            )
            .unwrap(),
            amd_blob
        );
        assert!(fs::metadata(&amd_blob).unwrap().modified().unwrap() > before);

        // Unlisted darwin skipped; listed missing arm64 fails closed.
        let skip_art = TempDir::new("art-skip");
        let only_amd = parse_sha256sums(&format!("{h_amd}  spawn-node-linux-amd64\n")).unwrap();
        let skipped = prepare_release(rel.path(), &only_amd, skip_art.path()).unwrap();
        assert!(
            !skipped.assets.contains_key("darwin/arm64")
                && !skip_art
                    .path()
                    .join("sha256")
                    .join(&h_dar[..2])
                    .join(&h_dar)
                    .exists()
        );
        let miss_rel = TempDir::new("rel-miss");
        write_bin(
            &miss_rel.path().join("spawn-node-linux-amd64"),
            b_amd,
            0o644,
        );
        let miss_sums = parse_sha256sums(&format!(
            "{h_amd}  spawn-node-linux-amd64\n{}  spawn-node-linux-arm64\n",
            "b".repeat(64)
        ))
        .unwrap();
        assert!(
            prepare_release(miss_rel.path(), &miss_sums, skip_art.path())
                .unwrap_err()
                .contains("stat release binary")
        );
    }

    #[test]
    fn release_symlink_guards_and_temp_blob_contract() {
        use std::os::unix::fs::OpenOptionsExt as _;

        let (rel, b_amd) = (TempDir::new("sym-base"), b"amd64\n");
        let h_amd = sha256_hex(b_amd);
        write_bin(&rel.path().join("spawn-node-linux-amd64"), b_amd, 0o644);
        let only_amd = parse_sha256sums(&format!("{h_amd}  spawn-node-linux-amd64\n")).unwrap();
        let (sym_rel, sym_tgt, sym_art) = (
            TempDir::new("sym-r"),
            TempDir::new("sym-t"),
            TempDir::new("sym-a"),
        );
        fs::write(sym_tgt.path().join("real"), b_amd).unwrap();
        std::os::unix::fs::symlink(
            sym_tgt.path().join("real"),
            sym_rel.path().join("spawn-node-linux-amd64"),
        )
        .unwrap();
        assert!(
            prepare_release(sym_rel.path(), &only_amd, sym_art.path())
                .unwrap_err()
                .contains("symlink")
        );
        let link_dir = sym_tgt.path().join("rel-link");
        std::os::unix::fs::symlink(rel.path(), &link_dir).unwrap();
        assert!(
            prepare_release(&link_dir, &only_amd, sym_art.path())
                .unwrap_err()
                .contains("symlink")
        );
        std::os::unix::fs::symlink(sym_tgt.path(), sym_art.path().join("sha256")).unwrap();
        assert!(
            prepare_release(rel.path(), &only_amd, sym_art.path())
                .unwrap_err()
                .contains("symlink")
        );

        let shard = TempDir::new("tmp-shard");
        let (p1, f1) = create_temp_blob(shard.path(), &"c".repeat(64)).unwrap();
        let (p2, f2) = create_temp_blob(shard.path(), &"c".repeat(64)).unwrap();
        assert_ne!(p1, p2);
        drop((f1, f2));
        assert!(
            matches!(fs::OpenOptions::new().write(true).create_new(true).custom_flags(nofollow_flags()).open(&p1), Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists)
        );
    }

    #[test]
    fn release_exec_safety_and_build_sha_contract() {
        let (exec_rel, exec_art) = (TempDir::new("exec-r"), TempDir::new("exec-a"));
        let marker = exec_rel.path().join("MARKER");
        let commit = "5a578ace6ae29d9cde45d9826d029e0f713efd34";
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$0\" > {marker:?}\necho \"spawn-node 0.1.7 {commit}\"\n"
        );
        let bin = exec_rel.path().join("spawn-node-linux-amd64");
        write_bin(&bin, script.as_bytes(), 0o755);
        let bad_sums =
            parse_sha256sums(&format!("{}  spawn-node-linux-amd64\n", "0".repeat(64))).unwrap();
        assert!(
            prepare_release(exec_rel.path(), &bad_sums, exec_art.path())
                .unwrap_err()
                .contains("does not match")
        );
        assert!(
            !marker.exists()
                && !exec_art
                    .path()
                    .join("sha256/00")
                    .join("0".repeat(64))
                    .exists()
        );

        let good_sums = parse_sha256sums(&format!(
            "{}  spawn-node-linux-amd64\n",
            sha256_hex(script.as_bytes())
        ))
        .unwrap();
        let staged = prepare_release(exec_rel.path(), &good_sums, exec_art.path())
            .unwrap()
            .amd64_staged
            .unwrap();
        assert_ne!(staged, bin);
        assert_eq!(
            resolve_build_sha(exec_rel.path(), Some(&"a".repeat(64)), None).unwrap(),
            "a".repeat(64)
        );
        assert!(resolve_build_sha(exec_rel.path(), Some("nope"), None).is_err());
        fs::write(
            exec_rel.path().join("RELEASE.json"),
            format!(r#"{{"build_sha":"{commit}","../x":"pwn"}}"#),
        )
        .unwrap();
        assert!(
            resolve_build_sha(exec_rel.path(), None, None)
                .unwrap_err()
                .contains("must not contain '/'")
        );
        fs::write(exec_rel.path().join("RELEASE.json"), "{bad").unwrap();
        assert!(resolve_build_sha(exec_rel.path(), None, None).is_err());
        fs::write(
            exec_rel.path().join("RELEASE.json"),
            format!(r#"{{"build_sha":"{commit}"}}"#),
        )
        .unwrap();
        assert_eq!(
            resolve_build_sha(exec_rel.path(), None, None).unwrap(),
            commit
        );
        fs::remove_file(exec_rel.path().join("RELEASE.json")).unwrap();
        assert!(resolve_build_sha(exec_rel.path(), None, None).is_err());
        assert_eq!(
            resolve_build_sha(exec_rel.path(), None, Some(&staged)).unwrap(),
            commit
        );
        assert_eq!(
            fs::read_to_string(&marker).unwrap(),
            staged.to_string_lossy()
        );
    }

    struct RaceFx {
        _a: TempDir,
        _res: TempDir,
        _rel: TempDir,
        art: PathBuf,
        results: PathBuf,
        rel: PathBuf,
        blob: PathBuf,
        hex: String,
        tag: String,
        sha: String,
    }
    fn race_fx(lbl: &str, r: u32) -> RaceFx {
        let (art_dir, res_dir, pkg_dir) = (
            TempDir::new(&format!("{lbl}-a-{r}")),
            TempDir::new(&format!("{lbl}-res-{r}")),
            TempDir::new(&format!("{lbl}-rel-{r}")),
        );
        let bytes = format!("r3 {lbl} round {r} unique payload\n").into_bytes();
        let hex = sha256_hex(&bytes);
        fs::write(pkg_dir.path().join("spawn-node-linux-amd64"), &bytes).unwrap();
        fs::write(
            pkg_dir.path().join("SHA256SUMS"),
            format!("{hex}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let blob = art_dir.path().join("sha256").join(&hex[..2]).join(&hex);
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::write(&blob, &bytes).unwrap();
        let old = SystemTime::now() - std::time::Duration::from_hours(720);
        fs::OpenOptions::new()
            .write(true)
            .open(&blob)
            .unwrap()
            .set_modified(old)
            .unwrap();
        RaceFx {
            art: art_dir.path().into(),
            results: res_dir.path().into(),
            rel: pkg_dir.path().into(),
            _a: art_dir,
            _res: res_dir,
            _rel: pkg_dir,
            blob,
            hex,
            tag: format!("v0.7.{r}"),
            sha: format!("0123456789abcdef0123456789abcdef{r:08x}"),
        }
    }

    #[test]
    fn release_ledger_publish_clear_gc_interleavings_and_concurrent_race_e2e() {
        // 1. Publish seq monotonicity, clear idempotence, and unverified publish refuses without ledger row.
        let s1 = TestSchema::new("node_release_cli");
        let st1 = pg_store(&s1);
        let fx0 = race_fx("e2e", 0);
        let p1 = publish_release(&st1, "v0.7.0", &fx0.rel, Some(&fx0.sha), &fx0.art).expect("pub1");
        assert_eq!(
            (
                p1.seq,
                p1.tag.as_str(),
                st1.node_release().unwrap().unwrap().seq
            ),
            (1, "v0.7.0", 1)
        );
        assert_eq!(
            publish_release(&st1, "v0.7.1", &fx0.rel, Some(&"f".repeat(40)), &fx0.art)
                .expect("pub2")
                .seq,
            2
        );
        assert_eq!(
            (
                st1.clear_node_release().unwrap(),
                st1.clear_node_release().unwrap(),
                st1.node_release().unwrap().is_none()
            ),
            (Some(2), None, true)
        );

        let bad_rel = TempDir::new("bad-pub");
        let marker = bad_rel.path().join("RAN");
        write_bin(
            &bad_rel.path().join("spawn-node-linux-amd64"),
            format!("#!/bin/sh\ntouch {marker:?}\n").as_bytes(),
            0o755,
        );
        fs::write(
            bad_rel.path().join("SHA256SUMS"),
            format!("{}  spawn-node-linux-amd64\n", "0".repeat(64)),
        )
        .unwrap();
        assert!(
            publish_release(&st1, "v0.7.2", bad_rel.path(), None, &fx0.art)
                .unwrap_err()
                .contains("does not match")
        );
        assert!(!marker.exists() && st1.node_release().unwrap().is_none());

        // 2. Interleaving 1: GC unlinks expired unprotected blob -> publish re-stages & commits.
        let fx1 = race_fx("il_gc", 1);
        let lk = crate::gc::acquire_release_gc_lock(&fx1.art).unwrap();
        let mut w = Vec::new();
        let out = crate::gc::sweep_artifacts(
            &fx1.art,
            &fx1.results,
            7,
            true,
            Some(&ActiveRemoteJobRefs::default()),
            None,
            SystemTime::now(),
            &mut w,
        )
        .unwrap();
        assert!(w.is_empty() && !out.pruned_artifacts.is_empty() && !fx1.blob.exists());
        drop(lk);
        let lk = crate::gc::acquire_release_gc_lock(&fx1.art).unwrap();
        publish_release(&st1, &fx1.tag, &fx1.rel, Some(&fx1.sha), &fx1.art).unwrap();
        drop(lk);
        assert_blob_intact(&fx1.blob, &fx1.hex);

        // 3. Interleaving 2: publish commits, blob re-aged 30d -> GC preserves via ledger digest.
        let old = SystemTime::now() - std::time::Duration::from_hours(720);
        fs::OpenOptions::new()
            .write(true)
            .open(&fx1.blob)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let lk = crate::gc::acquire_release_gc_lock(&fx1.art).unwrap();
        let rel = st1.node_release().unwrap().unwrap();
        let out2 = crate::gc::sweep_artifacts(
            &fx1.art,
            &fx1.results,
            7,
            true,
            Some(&ActiveRemoteJobRefs::default()),
            Some(&rel),
            SystemTime::now(),
            &mut w,
        )
        .unwrap();
        drop(lk);
        assert!(w.is_empty() && out2.pruned_artifacts.is_empty());
        assert_blob_intact(&fx1.blob, &fx1.hex);
    }

    #[test]
    fn release_concurrent_publish_vs_gc_race_e2e() {
        let s2 = TestSchema::new("pr350_r3_lock_race");
        let store = Arc::new(s2.store());
        for round in 0..12u32 {
            let fx = race_fx("race", round);
            let (ps, pa, pr, pt, psha) = (
                Arc::clone(&store),
                fx.art.clone(),
                fx.rel.clone(),
                fx.tag.clone(),
                fx.sha.clone(),
            );
            let pub_t = thread::spawn(move || -> Result<(), String> {
                let _l = crate::gc::acquire_release_gc_lock(&pa)?;
                publish_release(&ps, &pt, &pr, Some(&psha), &pa)?;
                Ok(())
            });
            let (gs, ga, gr) = (Arc::clone(&store), fx.art.clone(), fx.results.clone());
            let gc_t = thread::spawn(move || -> Result<Vec<String>, String> {
                let _l = crate::gc::acquire_release_gc_lock(&ga)?;
                let rel = gs.node_release().map_err(|e| e.to_string())?;
                let mut ws = Vec::new();
                crate::gc::sweep_artifacts(
                    &ga,
                    &gr,
                    7,
                    true,
                    Some(&ActiveRemoteJobRefs::default()),
                    rel.as_ref(),
                    SystemTime::now(),
                    &mut ws,
                )?;
                Ok(ws)
            });
            pub_t.join().unwrap().unwrap();
            assert!(gc_t.join().unwrap().unwrap().is_empty());
            let led = store.node_release().unwrap().unwrap();
            assert_eq!(led.tag, fx.tag);
            assert!(
                led.asset_digests()
                    .any(|d| d == format!("sha256:{}", fx.hex))
            );
            assert_blob_intact(&fx.blob, &fx.hex);
        }
    }
}
