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

    /// A unique temp directory removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "pr350-node-release-{label}-{}-{nanos}-{}",
                std::process::id(),
                TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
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

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex_encode(&Sha256::digest(bytes))
    }

    /// A unique directory created RELATIVE to the test process cwd (the
    /// spawn-cli crate root), removed on drop; used to pin relative `--dir`
    /// handling in the component walk.
    struct RelativeDir(PathBuf);

    impl RelativeDir {
        fn new(label: &str) -> Self {
            let name = format!(
                ".pr350-rel-{label}-{}-{}",
                std::process::id(),
                TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            fs::create_dir_all(&name).expect("create relative dir");
            Self(PathBuf::from(name))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for RelativeDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ensure_real_dir_accepts_relative_paths_walked_from_cwd() {
        let dir = RelativeDir::new("cwd");
        let checked = ensure_real_dir(dir.path(), "relative release dir")
            .expect("bare relative dir accepted");
        assert_eq!(checked, dir.path());

        // An explicit `./`-prefixed relative path must walk `$CWD/<name>`,
        // not `/<name>` (the pre-fix walk started at `/` and failed ENOENT).
        let dotted = PathBuf::from(".").join(dir.path());
        let checked =
            ensure_real_dir(&dotted, "dot-prefixed relative dir").expect("./relative dir accepted");
        assert_eq!(checked, dotted);
    }

    #[test]
    fn release_args_parse_off_and_publish_flags() {
        assert_eq!(parse_release_args(&words("off")).unwrap(), ReleaseArgs::Off);
        assert_eq!(
            parse_release_args(&words("v0.7.0")).unwrap(),
            ReleaseArgs::Publish {
                tag: "v0.7.0".into(),
                dir: None,
                build_sha: None,
            }
        );
        assert_eq!(
            parse_release_args(&words(
                "v0.7.0 --dir /srv/rel --build-sha 5a578ace6ae29d9cde45d9826d029e0f713efd34"
            ))
            .unwrap(),
            ReleaseArgs::Publish {
                tag: "v0.7.0".into(),
                dir: Some("/srv/rel".into()),
                build_sha: Some("5a578ace6ae29d9cde45d9826d029e0f713efd34".into()),
            }
        );
        // Flag order is free.
        assert_eq!(
            parse_release_args(&words("1.2.3 --build-sha abc1234 --dir /tmp/x")).unwrap(),
            ReleaseArgs::Publish {
                tag: "1.2.3".into(),
                dir: Some("/tmp/x".into()),
                build_sha: Some("abc1234".into()),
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
    }

    #[test]
    fn tag_rule_matches_the_ledger_check() {
        // The SQL rule is `^v?[A-Za-z0-9._-]{1,64}$`: a leading optional
        // single `v`, then 1..=64 body chars from the same alphabet.
        let ok_max = format!("v{}", "a".repeat(64));
        let bad_too_long = format!("v{}", "a".repeat(65));
        for ok in ["v0.1.7", "0.1.7", "v1", "v-", "release-2026.12.02_rc1"] {
            assert!(valid_tag(ok), "{ok}");
        }
        assert!(valid_tag(&ok_max), "{ok_max}");
        for bad in ["", "v", "bad tag", "v0.7.0!", "v/v1"] {
            assert!(!valid_tag(bad), "{bad}");
        }
        assert!(!valid_tag(&bad_too_long), "{bad_too_long}");
    }

    #[test]
    fn sha256sums_parser_accepts_standard_and_binary_lines() {
        let text = "\
335cbdabdf56a43279dba7d38340620d103ab17055fe4d0444239dd18f2e3b5f  spawn-node-linux-amd64
13024a00cc3ae6c54273656fe955ad9a6f3e78420e3c4771adecd8634adc77e7 *spawn-node-linux-arm64

f7c42eccee7f185918f7c061129043471862333f214528a6bb97b0edf78f84e8  spawn-node-darwin-arm64
";
        let sums = parse_sha256sums(text).unwrap();
        assert_eq!(
            sums["spawn-node-linux-amd64"],
            "335cbdabdf56a43279dba7d38340620d103ab17055fe4d0444239dd18f2e3b5f"
        );
        assert_eq!(
            sums["spawn-node-linux-arm64"],
            "13024a00cc3ae6c54273656fe955ad9a6f3e78420e3c4771adecd8634adc77e7"
        );
        let h = "a".repeat(64);
        let bad_lines = [
            "not a manifest\n".to_string(),
            // A single separator space (`hash name`) is not the sha256sum shape.
            format!("{h} spawn-node-linux-amd64\n"),
            // Non-hex digest.
            format!("{}\n", "z".repeat(64) + "  spawn-node-linux-amd64"),
            // No separator at all.
            format!("{h}spawn-node-linux-amd64\n"),
            // Digest too short.
            format!("{:063x}  spawn-node-linux-amd64\n", 0u8),
            // Empty manifest.
            String::new(),
            // Only blank lines.
            "\n\n  \n".to_string(),
        ];
        for bad in &bad_lines {
            assert!(parse_sha256sums(bad).is_err(), "{bad:?}");
        }
        // A duplicate name is refused.
        let dup = format!("{h}  a\n{h}  a\n");
        assert!(parse_sha256sums(&dup).is_err());
        // Uppercase digests are accepted by the parser and normalized.
        let upper = format!("{}  spawn-node-linux-amd64\n", "A".repeat(64));
        assert_eq!(
            parse_sha256sums(&upper).unwrap()["spawn-node-linux-amd64"],
            "a".repeat(64)
        );
    }

    #[test]
    fn version_output_parser_takes_the_longest_hex_token() {
        let real = b"spawn-node 0.1.0 5a578ace6ae29d9cde45d9826d029e0f713efd34\n";
        assert_eq!(
            parse_version_build_sha(real).as_deref(),
            Some("5a578ace6ae29d9cde45d9826d029e0f713efd34")
        );
        assert_eq!(
            parse_version_build_sha(b"spawn-node 0.1.7 abc1234\n").as_deref(),
            Some("abc1234")
        );
        assert!(parse_version_build_sha(b"spawn-node 0.1.7\n").is_none());
        assert!(parse_version_build_sha(b"nothing here\n").is_none());
    }

    /// Write a fake release source binary at the canonical non-executable
    /// mode `0o644` explicitly: `fs::write` honors the process umask, and the
    /// CI contract runs the suite under umask `0077`, which would otherwise
    /// leave the fake source at `0o600` and break the `0o744` staging check.
    #[cfg(unix)]
    fn write_fake_source_binary(path: &Path, bytes: &[u8]) {
        use std::os::unix::fs::PermissionsExt as _;
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[cfg(not(unix))]
    fn write_fake_source_binary(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    /// Build a fake release directory. The amd64 binary and its manifest
    /// line are always present; the arm64 file and its manifest line are
    /// both written only when `with_arm64_file` is true. A platform whose
    /// manifest KEY is absent is skipped by the iteration; a key that is
    /// listed but whose file is missing is a fail-closed stat error (see
    /// `prepare_release_refuses_a_listed_binary_that_is_missing`).
    fn fake_release_dir(with_arm64_file: bool) -> (TempDir, String, String) {
        let dir = TempDir::new("rel");
        let amd64_bytes = b"fake spawn-node linux/amd64 binary contents\n";
        let arm64_bytes = b"fake spawn-node linux/arm64 binary contents\n";
        write_fake_source_binary(&dir.path().join("spawn-node-linux-amd64"), amd64_bytes);
        let amd64_hex = sha256_hex(amd64_bytes);
        let arm64_hex = sha256_hex(arm64_bytes);
        // The manifest names exactly the platforms whose files are present.
        let mut sums = format!("{amd64_hex}  spawn-node-linux-amd64\n");
        if with_arm64_file {
            write_fake_source_binary(&dir.path().join("spawn-node-linux-arm64"), arm64_bytes);
            let _ = writeln!(sums, "{arm64_hex}  spawn-node-linux-arm64");
        }
        fs::write(dir.path().join("SHA256SUMS"), sums).unwrap();
        (dir, amd64_hex, arm64_hex)
    }

    #[test]
    fn assets_are_staged_atomic_cas_paths_and_reused() {
        let (rel, amd64_hex, arm64_hex) = fake_release_dir(false);
        let artifacts = TempDir::new("art");
        let sums_text = fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap();
        let sums = parse_sha256sums(&sums_text).unwrap();

        let prepared = prepare_release(rel.path(), &sums, artifacts.path()).unwrap();
        let assets = prepared.assets;
        // Only the present amd64 binary is staged; the absent arm64 is skipped.
        assert_eq!(
            assets,
            BTreeMap::from([("linux/amd64".to_string(), format!("sha256:{amd64_hex}"))])
        );
        // The verified amd64 blob is the staged CAS path (not the source).
        let blob = artifacts
            .path()
            .join("sha256")
            .join(&amd64_hex[..2])
            .join(&amd64_hex);
        assert_eq!(prepared.amd64_staged.as_deref(), Some(blob.as_path()));
        assert!(blob.is_file(), "CAS blob at {}", blob.display());
        let mut blob_file = open_regular_no_follow(&blob).unwrap();
        assert_eq!(hash_open_file(&mut blob_file).unwrap(), amd64_hex);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&blob).unwrap().permissions().mode() & 0o777;
            // The fake source is 0o644; prepare preserves those bits and then
            // adds owner-execute so the verified blob can run `version`.
            assert_eq!(mode, 0o744, "blob mode {mode:o}");
        }
        // No temp files left behind.
        let mut leftovers = Vec::new();
        for entry in fs::read_dir(artifacts.path().join("sha256").join(&amd64_hex[..2])).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                leftovers.push(name);
            }
        }
        assert!(leftovers.is_empty(), "{leftovers:?}");
        // Republish: the existing correct blob is reused (mtime refreshed), no error.
        let again = prepare_release(rel.path(), &sums, artifacts.path()).unwrap();
        assert_eq!(again.assets, assets);

        // With the arm64 file AND its manifest line added, both platforms
        // are published from the same CAS root (the amd64 blob is reused).
        let arm_bytes = b"fake spawn-node linux/arm64 binary contents\n";
        write_fake_source_binary(&rel.path().join("spawn-node-linux-arm64"), arm_bytes);
        let sums_path = rel.path().join("SHA256SUMS");
        let mut sums_text = fs::read_to_string(&sums_path).unwrap();
        let _ = writeln!(sums_text, "{arm64_hex}  spawn-node-linux-arm64");
        fs::write(&sums_path, sums_text).unwrap();
        let sums_both = parse_sha256sums(&fs::read_to_string(&sums_path).unwrap()).unwrap();
        let assets_both = prepare_release(rel.path(), &sums_both, artifacts.path())
            .unwrap()
            .assets;
        assert_eq!(assets_both["linux/arm64"], format!("sha256:{arm64_hex}"));
        assert!(
            artifacts
                .path()
                .join("sha256")
                .join(&arm64_hex[..2])
                .join(&arm64_hex)
                .is_file()
        );
    }

    #[test]
    fn darwin_arm64_is_staged_with_the_linux_binaries_and_skipped_without_a_manifest_line() {
        let rel = TempDir::new("rel-darwin");
        let amd64_bytes = b"fake spawn-node linux/amd64 binary contents\n";
        let arm64_bytes = b"fake spawn-node linux/arm64 binary contents\n";
        let darwin_bytes = b"fake spawn-node darwin/arm64 binary contents\n";
        write_fake_source_binary(&rel.path().join("spawn-node-linux-amd64"), amd64_bytes);
        write_fake_source_binary(&rel.path().join("spawn-node-linux-arm64"), arm64_bytes);
        write_fake_source_binary(&rel.path().join("spawn-node-darwin-arm64"), darwin_bytes);
        let amd64_hex = sha256_hex(amd64_bytes);
        let arm64_hex = sha256_hex(arm64_bytes);
        let darwin_hex = sha256_hex(darwin_bytes);
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!(
                "{amd64_hex}  spawn-node-linux-amd64\n\
                 {arm64_hex}  spawn-node-linux-arm64\n\
                 {darwin_hex}  spawn-node-darwin-arm64\n"
            ),
        )
        .unwrap();
        let artifacts = TempDir::new("art-darwin");
        let sums =
            parse_sha256sums(&fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap()).unwrap();

        let prepared = prepare_release(rel.path(), &sums, artifacts.path()).unwrap();
        assert_eq!(
            prepared.assets,
            BTreeMap::from([
                ("darwin/arm64".to_string(), format!("sha256:{darwin_hex}")),
                ("linux/amd64".to_string(), format!("sha256:{amd64_hex}")),
                ("linux/arm64".to_string(), format!("sha256:{arm64_hex}")),
            ])
        );
        // The darwin blob is content-addressed and re-hashes to its digest.
        let darwin_blob = artifacts
            .path()
            .join("sha256")
            .join(&darwin_hex[..2])
            .join(&darwin_hex);
        assert!(
            darwin_blob.is_file(),
            "darwin CAS blob at {}",
            darwin_blob.display()
        );
        let mut darwin_file = open_regular_no_follow(&darwin_blob).unwrap();
        assert_eq!(hash_open_file(&mut darwin_file).unwrap(), darwin_hex);
        let amd64_blob = artifacts
            .path()
            .join("sha256")
            .join(&amd64_hex[..2])
            .join(&amd64_hex);
        // Only the Linux amd64 blob is the version-fallback candidate; the
        // darwin binary is never executed on the Linux owner host, so it is
        // not given owner-execute on top of its preserved 0o644 mode.
        assert_eq!(prepared.amd64_staged.as_deref(), Some(amd64_blob.as_path()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let darwin_mode = fs::metadata(&darwin_blob).unwrap().permissions().mode() & 0o777;
            assert_eq!(darwin_mode, 0o644, "darwin blob mode {darwin_mode:o}");
            let amd64_mode = fs::metadata(&amd64_blob).unwrap().permissions().mode() & 0o777;
            assert_eq!(amd64_mode, 0o744, "amd64 blob mode {amd64_mode:o}");
        }

        // Absent from SHA256SUMS -> skipped, even though the darwin file is
        // present on disk (the manifest, not the directory, drives staging).
        let skip_rel = TempDir::new("rel-darwin-skip");
        write_fake_source_binary(&skip_rel.path().join("spawn-node-linux-amd64"), amd64_bytes);
        write_fake_source_binary(
            &skip_rel.path().join("spawn-node-darwin-arm64"),
            darwin_bytes,
        );
        fs::write(
            skip_rel.path().join("SHA256SUMS"),
            format!("{amd64_hex}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let skip_artifacts = TempDir::new("art-darwin-skip");
        let skip_sums =
            parse_sha256sums(&fs::read_to_string(skip_rel.path().join("SHA256SUMS")).unwrap())
                .unwrap();
        let skipped = prepare_release(skip_rel.path(), &skip_sums, skip_artifacts.path()).unwrap();
        assert!(
            !skipped.assets.contains_key("darwin/arm64"),
            "a darwin binary without a SHA256SUMS entry is skipped: {:?}",
            skipped.assets
        );
        assert_eq!(skipped.assets["linux/amd64"], format!("sha256:{amd64_hex}"));
        assert!(
            !skip_artifacts
                .path()
                .join("sha256")
                .join(&darwin_hex[..2])
                .join(&darwin_hex)
                .exists(),
            "an unlisted darwin binary must not be staged"
        );
    }

    #[test]
    fn a_manifest_digest_mismatch_refuses_the_release() {
        let rel = TempDir::new("rel-bad");
        let bytes = b"actual binary bytes";
        fs::write(rel.path().join("spawn-node-linux-amd64"), bytes).unwrap();
        let wrong = "0".repeat(64);
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!("{wrong}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("art-bad");
        let sums =
            parse_sha256sums(&fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap()).unwrap();
        let error = prepare_release(rel.path(), &sums, artifacts.path()).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        // No ledger-independent partial blob is published under the wrong name.
        assert!(
            !artifacts
                .path()
                .join("sha256")
                .join("00")
                .join(&wrong)
                .exists()
        );
    }

    #[test]
    fn strict_manifest_entry_accepts_exact_and_dot_slash_only() {
        let canonical = "spawn-node-linux-amd64";
        let digest = "a".repeat(64);
        let mut sums = BTreeMap::new();
        sums.insert(canonical.to_string(), digest.clone());
        let (name, got) = strict_manifest_entry(&sums, canonical).unwrap().unwrap();
        assert_eq!(name, canonical);
        assert_eq!(got, digest);

        let mut sums = BTreeMap::new();
        sums.insert(format!("./{canonical}"), digest.clone());
        let (name, _) = strict_manifest_entry(&sums, canonical).unwrap().unwrap();
        assert_eq!(name, format!("./{canonical}"));

        // Traversal / absolute / nested / backslash suffix shapes are rejected
        // even when a bare exact entry is absent.
        for hostile in [
            format!("../{canonical}"),
            format!("/opt/spawn/{canonical}"),
            format!("subdir/{canonical}"),
            format!("..\\{canonical}"),
            format!("C:\\spawn\\{canonical}"),
            format!("./../{canonical}"),
        ] {
            let mut sums = BTreeMap::new();
            sums.insert(hostile.clone(), digest.clone());
            let error =
                strict_manifest_entry(&sums, canonical).expect_err("hostile key must be refused");
            assert!(
                error.contains("not the exact file name"),
                "{hostile}: {error}"
            );
        }

        // A hostile suffix key alongside a valid exact key is still an error
        // (the manifest as a whole is untrusted).
        let mut sums = BTreeMap::new();
        sums.insert(canonical.to_string(), digest.clone());
        sums.insert(format!("../{canonical}"), digest);
        assert!(strict_manifest_entry(&sums, canonical).is_err());

        // No entry at all -> None (platform absent from this release).
        let sums: BTreeMap<String, String> = BTreeMap::new();
        assert!(strict_manifest_entry(&sums, canonical).unwrap().is_none());
    }

    #[test]
    fn prepare_release_refuses_a_listed_binary_that_is_missing() {
        let rel = TempDir::new("rel-missing");
        let amd64_bytes = b"fake spawn-node linux/amd64 binary contents\n";
        let amd64_hex = sha256_hex(amd64_bytes);
        fs::write(rel.path().join("spawn-node-linux-amd64"), amd64_bytes).unwrap();
        // The manifest lists arm64, but the arm64 file was never shipped.
        let arm64_hex = "b".repeat(64);
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!("{amd64_hex}  spawn-node-linux-amd64\n{arm64_hex}  spawn-node-linux-arm64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("art-missing");
        let sums =
            parse_sha256sums(&fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap()).unwrap();
        let error = prepare_release(rel.path(), &sums, artifacts.path()).unwrap_err();
        assert!(
            error.contains("stat release binary") && error.contains("spawn-node-linux-arm64"),
            "missing listed arm64 must fail closed: {error}"
        );
    }

    #[test]
    fn prepare_release_refuses_symlinked_binary_and_symlinked_directories() {
        // Symlinked release binary.
        let rel = TempDir::new("rel-sym-bin");
        let target = TempDir::new("rel-sym-bin-target");
        let bytes = b"symlink target binary";
        fs::write(target.path().join("real-node"), bytes).unwrap();
        let digest = sha256_hex(bytes);
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            target.path().join("real-node"),
            rel.path().join("spawn-node-linux-amd64"),
        )
        .unwrap();
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!("{digest}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("art-sym-bin");
        let sums =
            parse_sha256sums(&fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap()).unwrap();
        let error = prepare_release(rel.path(), &sums, artifacts.path()).unwrap_err();
        assert!(error.contains("symlink"), "{error}");

        // Symlinked release directory itself.
        let real_rel = TempDir::new("rel-real");
        fs::write(real_rel.path().join("spawn-node-linux-amd64"), bytes).unwrap();
        fs::write(
            real_rel.path().join("SHA256SUMS"),
            format!("{digest}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let link_parent = TempDir::new("rel-link-parent");
        let link = link_parent.path().join("release-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(real_rel.path(), &link).unwrap();
        let artifacts2 = TempDir::new("art-sym-dir");
        let sums2 =
            parse_sha256sums(&fs::read_to_string(real_rel.path().join("SHA256SUMS")).unwrap())
                .unwrap();
        let error = prepare_release(&link, &sums2, artifacts2.path()).unwrap_err();
        assert!(error.contains("symlink"), "{error}");

        // Symlinked CAS `sha256` directory.
        let rel3 = TempDir::new("rel-cas-sym");
        fs::write(rel3.path().join("spawn-node-linux-amd64"), bytes).unwrap();
        fs::write(
            rel3.path().join("SHA256SUMS"),
            format!("{digest}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts3 = TempDir::new("art-cas-sym");
        let cas_target = TempDir::new("cas-real");
        #[cfg(unix)]
        std::os::unix::fs::symlink(cas_target.path(), artifacts3.path().join("sha256")).unwrap();
        let sums3 =
            parse_sha256sums(&fs::read_to_string(rel3.path().join("SHA256SUMS")).unwrap()).unwrap();
        let error = prepare_release(rel3.path(), &sums3, artifacts3.path()).unwrap_err();
        assert!(error.contains("symlink"), "{error}");
    }

    #[test]
    fn create_temp_blob_names_are_unique_and_create_new() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let shard = TempDir::new("tmp-blob-shard");
        let hex = "c".repeat(64);
        let (p1, f1) = create_temp_blob(shard.path(), &hex).unwrap();
        let (p2, f2) = create_temp_blob(shard.path(), &hex).unwrap();
        assert_ne!(p1, p2);
        assert!(p1.is_file() && p2.is_file());
        drop(f1);
        drop(f2);
        // create_new semantics: opening an existing name with create_new fails.
        let again = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(nofollow_flags())
            .open(&p1);
        assert!(matches!(again, Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists));
        let _ = fs::remove_file(p1);
        let _ = fs::remove_file(p2);
    }

    #[test]
    fn substituted_unverified_binary_is_never_executed() {
        let rel = TempDir::new("rel-subst");
        let marker = rel.path().join("EXECUTED-MARKER");
        // A planted executable "node" that touches a marker and prints a commit.
        let script = format!(
            "#!/bin/sh\ntouch {marker:?}\necho \"spawn-node 0.1.7 5a578ace6ae29d9cde45d9826d029e0f713efd34\"\n"
        );
        let bin = rel.path().join("spawn-node-linux-amd64");
        fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The manifest claims a digest that does NOT match the planted script.
        let claimed = "0".repeat(64);
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!("{claimed}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("art-subst");
        let sums =
            parse_sha256sums(&fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap()).unwrap();

        // prepare fails on the digest mismatch ...
        let error = prepare_release(rel.path(), &sums, artifacts.path()).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        // ... and the planted binary was never executed (no marker).
        assert!(
            !marker.exists(),
            "substituted binary was executed before verification"
        );

        // publish_release with no --build-sha and no RELEASE.json must fail at
        // verification/staging (before the version fallback) and still never
        // execute the source binary; no ledger row is written.
        let schema = TestSchema::new("node_release_subst");
        let store = PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("connect");
        let artifacts2 = TempDir::new("art-subst-pub");
        let error =
            publish_release(&store, "v0.7.0", rel.path(), None, artifacts2.path()).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        assert!(!marker.exists(), "substituted binary ran during publish");
        assert!(
            store.node_release().unwrap().is_none(),
            "no ledger row on failure"
        );
    }

    #[test]
    fn version_fallback_executes_only_the_verified_staged_blob() {
        let rel = TempDir::new("rel-ver-exec");
        let marker = rel.path().join("staged-path-marker");
        let commit = "5a578ace6ae29d9cde45d9826d029e0f713efd34";
        // The script records its own argv[0] ($0) and prints the commit.
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$0\" > {marker:?}\necho \"spawn-node 0.1.7 {commit}\"\n"
        );
        let bin = rel.path().join("spawn-node-linux-amd64");
        fs::write(&bin, &script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let digest = sha256_hex(script.as_bytes());
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!("{digest}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("art-ver-exec");
        let sums =
            parse_sha256sums(&fs::read_to_string(rel.path().join("SHA256SUMS")).unwrap()).unwrap();

        let prepared = prepare_release(rel.path(), &sums, artifacts.path()).unwrap();
        let staged = prepared.amd64_staged.clone().expect("amd64 staged path");
        assert_ne!(staged, bin, "must execute the CAS copy, not the source");

        let sha = resolve_build_sha(rel.path(), None, prepared.amd64_staged.as_deref()).unwrap();
        assert_eq!(sha, commit);
        // The executed $0 was the staged CAS blob path.
        let recorded = fs::read_to_string(&marker).unwrap();
        assert_eq!(
            recorded.as_str(),
            staged.to_string_lossy().as_ref(),
            "script ran as {recorded:?}"
        );
    }

    #[test]
    fn reused_cas_blob_mtime_is_refreshed_before_ledger() {
        let artifacts = TempDir::new("art-touch");
        let source_dir = TempDir::new("src-touch");
        let bytes = b"reused blob content that is already in the CAS\n";
        let hex = sha256_hex(bytes);
        let source = source_dir.path().join("spawn-node-linux-amd64");
        fs::write(&source, bytes).unwrap();

        // Pre-create the CAS blob with a 30-day-old mtime (expired under the
        // GC retention window).
        let shard_dir = artifacts.path().join("sha256").join(&hex[..2]);
        fs::create_dir_all(&shard_dir).unwrap();
        let blob = shard_dir.join(&hex);
        fs::write(&blob, bytes).unwrap();
        let old = SystemTime::now() - std::time::Duration::from_hours(720);
        {
            let file = fs::OpenOptions::new().write(true).open(&blob).unwrap();
            file.set_modified(old).unwrap();
        }
        let before = fs::metadata(&blob).unwrap().modified().unwrap();

        // stage_blob reuse must verify and touch the mtime to now.
        let staged = stage_blob(artifacts.path(), &hex, &source, 0o755).unwrap();
        assert_eq!(staged, blob);
        let after = fs::metadata(&blob).unwrap().modified().unwrap();
        assert!(
            after > before,
            "mtime not refreshed: {before:?} -> {after:?}"
        );
        let age = SystemTime::now().duration_since(after).unwrap_or_default();
        assert!(
            age < std::time::Duration::from_mins(2),
            "touched mtime too old: {age:?}"
        );
    }

    #[test]
    fn build_sha_resolution_order_is_flag_release_json_then_version() {
        let dir = TempDir::new("sha-resolve");
        let flag_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            resolve_build_sha(dir.path(), Some(flag_sha), None).unwrap(),
            flag_sha
        );
        // Explicit flag is validated even when the dir is empty.
        assert!(resolve_build_sha(dir.path(), Some("nope"), None).is_err());

        let json_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        fs::write(
            dir.path().join("RELEASE.json"),
            format!(r#"{{"tag":"v0.7.0","build_sha":"{json_sha}"}}"#),
        )
        .unwrap();
        assert_eq!(resolve_build_sha(dir.path(), None, None).unwrap(), json_sha);
        // A malformed RELEASE.json is a hard error, not a silent fallback.
        fs::write(dir.path().join("RELEASE.json"), "{not json").unwrap();
        assert!(resolve_build_sha(dir.path(), None, None).is_err());
        fs::write(dir.path().join("RELEASE.json"), r#"{"tag":"v0.7.0"}"#).unwrap();
        assert!(resolve_build_sha(dir.path(), None, None).is_err());

        // No RELEASE.json: the verified staged version script is parsed. The
        // source script is never executed directly; prepare stages it first.
        fs::remove_file(dir.path().join("RELEASE.json")).unwrap();
        let commit = "5a578ace6ae29d9cde45d9826d029e0f713efd34";
        let script = format!("#!/bin/sh\necho \"spawn-node 0.1.7 {commit}\"\n");
        let bin = dir.path().join("spawn-node-linux-amd64");
        fs::write(&bin, &script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let digest = sha256_hex(script.as_bytes());
        fs::write(
            dir.path().join("SHA256SUMS"),
            format!("{digest}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("sha-resolve-art");
        let sums =
            parse_sha256sums(&fs::read_to_string(dir.path().join("SHA256SUMS")).unwrap()).unwrap();
        let prepared = prepare_release(dir.path(), &sums, artifacts.path()).unwrap();
        assert_eq!(
            resolve_build_sha(dir.path(), None, prepared.amd64_staged.as_deref()).unwrap(),
            commit
        );
        // Without a staged blob the version fallback is a clear error rather
        // than executing the unverified source path.
        assert!(resolve_build_sha(dir.path(), None, None).is_err());
    }

    /// End-to-end through the real owner store: publish stages blobs and
    /// writes the singleton row LAST; a second publish bumps the monotonic
    /// seq; `off` clears the row but the sequence never reuses.
    #[test]
    fn publish_and_clear_the_release_ledger_on_a_real_schema() {
        let schema = TestSchema::new("node_release_cli");
        let store = PostgresStore::connect_in_schema_with_options(
            schema.url(),
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("connect");

        let rel = TempDir::new("rel-e2e");
        let binary = b"e2e fake spawn-node amd64 binary";
        fs::write(rel.path().join("spawn-node-linux-amd64"), binary).unwrap();
        let digest = sha256_hex(binary);
        fs::write(
            rel.path().join("SHA256SUMS"),
            format!("{digest}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let artifacts = TempDir::new("art-e2e");
        let sha = "0123456789abcdef0123456789abcdef01234567";

        let first = publish_release(&store, "v0.7.0", rel.path(), Some(sha), artifacts.path())
            .expect("publish v0.7.0");
        assert_eq!(first.seq, 1);
        assert_eq!(first.tag, "v0.7.0");
        assert_eq!(first.build_sha, sha);
        assert_eq!(
            first.assets.get("linux/amd64").map(String::as_str),
            Some(format!("sha256:{digest}").as_str())
        );
        let read_back = store.node_release().unwrap().expect("row stored");
        assert_eq!(read_back.seq, 1);
        assert!(
            artifacts
                .path()
                .join("sha256")
                .join(&digest[..2])
                .join(&digest)
                .is_file()
        );

        // Republish with a new tag: seq advances (never reuses 1).
        let sha2 = "fedcba9876543210fedcba9876543210fedcba98";
        let second = publish_release(&store, "v0.7.1", rel.path(), Some(sha2), artifacts.path())
            .expect("publish v0.7.1");
        assert_eq!(second.seq, 2);

        // Clear: the row goes away and the deleted seq is reported.
        assert_eq!(store.clear_node_release().unwrap(), Some(2));
        assert!(store.node_release().unwrap().is_none());
        // Clearing again is idempotent (None).
        assert_eq!(store.clear_node_release().unwrap(), None);
    }

    // ── R3 P2: manifest hardening (tag parity is covered in web + SQL) ──

    #[test]
    fn release_json_validation_rejects_slash_shaped_keys() {
        let good = serde_json::json!({
            "build_sha": "0123456789abcdef0123456789abcdef01234567",
            "tag": "v0.7.0",
            "nested": {"flat": 1, "ok": [true, null, "x"]},
        });
        validate_release_json_keys(&good).expect("flat and nested-flat keys accepted");

        for bad in [
            serde_json::json!({
                "build_sha": "0123456789abcdef0123456789abcdef01234567",
                "../evil": 1
            }),
            serde_json::json!({"nested": {"a/b": 1}}),
            serde_json::json!({"items": [{"x/y": 2}]}),
            serde_json::json!({"a": {"b": [{"c/d": 3}]}}),
        ] {
            let err = validate_release_json_keys(&bad)
                .expect_err("a slash-shaped manifest key is rejected");
            assert!(err.contains("must not contain '/'"), "{err}");
        }
    }

    #[test]
    fn manifest_reader_reads_regular_and_refuses_symlink_and_missing() {
        let dir = TempDir::new("manifest-nofollow");
        let regular = dir.path().join("SHA256SUMS");
        fs::write(
            &regular,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  \
             spawn-node-linux-amd64\n",
        )
        .unwrap();
        let text = read_manifest_no_follow(&regular)
            .expect("read regular manifest")
            .expect("present manifest");
        assert!(text.contains("spawn-node-linux-amd64"));

        // A missing manifest keeps the caller's fallback semantics (Ok(None)).
        assert!(
            read_manifest_no_follow(&dir.path().join("RELEASE.json"))
                .expect("missing manifest is Ok(None)")
                .is_none()
        );

        // A symlinked final component is refused by O_NOFOLLOW even though
        // its target is a perfectly regular owner file.
        let target_dir = TempDir::new("manifest-nofollow-target");
        let target = target_dir.path().join("RELEASE.json");
        fs::write(
            &target,
            b"{\"build_sha\":\"0123456789abcdef0123456789abcdef01234567\"}",
        )
        .unwrap();
        let link = dir.path().join("RELEASE.json");
        std::os::unix::fs::symlink(&target, &link).expect("create manifest symlink");
        let err = read_manifest_no_follow(&link).expect_err("symlinked manifest refused");
        assert!(
            err.contains("O_NOFOLLOW") || err.contains("not a regular"),
            "the refusal must name the no-follow/regular-file guard: {err}"
        );
    }

    /// Issue #467: a hostile FIFO at the manifest path must not block the open
    /// (which runs while `.release-gc.lock` is held). With `O_NONBLOCK` the
    /// open returns at once and the `fstat` regular-file check rejects the
    /// FIFO immediately. A plain blocking `O_RDONLY` open would hang this call
    /// until a writer appears; the channel timeout turns that regression into a
    /// test failure instead of a stall.
    #[cfg(unix)]
    #[test]
    fn manifest_reader_refuses_a_fifo_without_blocking() {
        let dir = TempDir::new("manifest-fifo");
        let fifo = dir.path().join("SHA256SUMS");
        let mk = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo runs");
        assert!(mk.success(), "mkfifo {fifo:?}");

        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.clone();
        std::thread::spawn(move || {
            let outcome = read_manifest_no_follow(&path);
            let _ = tx.send(outcome);
        });
        let outcome = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the FIFO manifest open must return immediately (O_NONBLOCK), not block");
        let err = outcome.expect_err("a FIFO manifest is not a regular file");
        assert!(
            err.contains("not a regular"),
            "the FIFO must be rejected by the regular-file fstat guard: {err}"
        );
    }

    #[test]
    fn resolve_build_sha_rejects_slash_key_and_accepts_clean_json() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let bad = TempDir::new("json-slash-key");
        fs::write(
            bad.path().join("RELEASE.json"),
            format!(r#"{{"build_sha":"{sha}","../spawn-node-linux-amd64":"pwn"}}"#),
        )
        .unwrap();
        let err = resolve_build_sha(bad.path(), None, None)
            .expect_err("a slash sibling key fails build-SHA resolution");
        assert!(err.contains("must not contain '/'"), "{err}");

        let clean = TempDir::new("json-clean");
        fs::write(
            clean.path().join("RELEASE.json"),
            format!(r#"{{"build_sha":"{sha}"}}"#),
        )
        .unwrap();
        assert_eq!(
            resolve_build_sha(clean.path(), None, None)
                .expect("a clean RELEASE.json resolves its build_sha"),
            sha
        );
    }

    // ── R3 P1#2: publish vs GC blob pruning serialization ──

    /// One round's unique release tree plus a pre-aged CAS copy, shared by
    /// the deterministic interleaving tests and the threaded race test.
    struct RaceFixture {
        _art: TempDir,
        _results: TempDir,
        _rel: TempDir,
        art: PathBuf,
        results: PathBuf,
        rel: PathBuf,
        blob: PathBuf,
        hex: String,
        tag: String,
        build_sha: String,
    }

    fn race_fixture(label: &str, round: u32) -> RaceFixture {
        let art_dir = TempDir::new(&format!("{label}-art-{round}"));
        let results_dir = TempDir::new(&format!("{label}-results-{round}"));
        let rel_dir = TempDir::new(&format!("{label}-rel-{round}"));
        let art = art_dir.path().to_path_buf();
        let results = results_dir.path().to_path_buf();
        let rel = rel_dir.path().to_path_buf();
        let bytes = format!("r3 {label} round {round} unique release payload\n").into_bytes();
        let hex = sha256_hex(&bytes);
        fs::write(rel_dir.path().join("spawn-node-linux-amd64"), &bytes).unwrap();
        fs::write(
            rel_dir.path().join("SHA256SUMS"),
            format!("{hex}  spawn-node-linux-amd64\n"),
        )
        .unwrap();
        let blob = art.join("sha256").join(&hex[..2]).join(&hex);
        fs::create_dir_all(blob.parent().unwrap()).unwrap();
        fs::write(&blob, &bytes).unwrap();
        // The pre-staged CAS copy is 30 days old, past the 7-day retention:
        // an unprotected sweep would unlink it.
        let old = SystemTime::now() - std::time::Duration::from_hours(720);
        let aged = fs::OpenOptions::new().write(true).open(&blob).unwrap();
        aged.set_modified(old).unwrap();
        drop(aged);
        let tag = format!("v0.7.{round}");
        let build_sha = format!("0123456789abcdef0123456789abcdef{round:08x}");
        RaceFixture {
            _art: art_dir,
            _results: results_dir,
            _rel: rel_dir,
            art,
            results,
            rel,
            blob,
            hex,
            tag,
            build_sha,
        }
    }

    /// Re-open a committed CAS blob through O_NOFOLLOW and verify its hash.
    fn assert_blob_intact(blob: &Path, hex: &str) {
        assert!(
            blob.is_file(),
            "the committed release's CAS file must exist: {}",
            blob.display()
        );
        let mut file = open_regular_no_follow(blob).expect("open committed blob O_NOFOLLOW");
        let actual = hash_open_file(&mut file).expect("hash committed blob");
        assert_eq!(
            actual, hex,
            "the committed CAS file must re-hash to the ledger digest"
        );
    }

    /// Interleaving 1: GC holds the release/GC lock and unlinks the expired,
    /// unprotected blob BEFORE publish acquires the lock. Publish then finds
    /// the blob absent and freshly re-stages it, committing the ledger last;
    /// the committed CAS file must exist with a valid SHA-256.
    #[test]
    fn r3_interleave_gc_unlinks_before_publish_restages() {
        let schema = TestSchema::new("pr350_r3_il_gc_first");
        let store = schema.store();
        let fx = race_fixture("il_gc_first", 0);

        // GC critical section as `gc::standard_sweeps` runs it: the lock is
        // taken before any DB use; here no release is armed yet.
        let gc_lock = crate::gc::acquire_release_gc_lock(&fx.art).expect("gc lock");
        let refs = ActiveRemoteJobRefs::default();
        let mut warnings = Vec::new();
        let gc_outcome = crate::gc::sweep_artifacts(
            &fx.art,
            &fx.results,
            7,
            true,
            Some(&refs),
            None,
            SystemTime::now(),
            &mut warnings,
        )
        .expect("gc sweep");
        assert!(warnings.is_empty(), "gc warnings: {warnings:?}");
        assert_eq!(
            gc_outcome.pruned_artifacts,
            vec![format!("sha256/{}/{}", &fx.hex[..2], fx.hex)],
            "GC unlinks the expired unprotected pre-staged blob"
        );
        assert!(
            !fx.blob.exists(),
            "the GC-first interleaving really unlinks"
        );
        drop(gc_lock);

        // Publish critical section: same lock, then stage (absent blob ->
        // fresh copy) and the ledger commit as the LAST step.
        let pub_lock = crate::gc::acquire_release_gc_lock(&fx.art).expect("publish lock");
        let published = publish_release(&store, &fx.tag, &fx.rel, Some(&fx.build_sha), &fx.art)
            .expect("publish after the GC unlink re-stages the blob");
        drop(pub_lock);

        assert_eq!(published.tag, fx.tag);
        assert_eq!(
            published.assets.get("linux/amd64").map(String::as_str),
            Some(format!("sha256:{}", fx.hex).as_str())
        );
        assert_blob_intact(&fx.blob, &fx.hex);
        let ledger = store
            .node_release()
            .unwrap()
            .expect("the ledger is committed");
        assert_eq!(ledger.tag, fx.tag);
        assert!(
            ledger
                .asset_digests()
                .any(|digest| digest == format!("sha256:{}", fx.hex)),
            "the committed ledger references the re-staged digest"
        );
    }

    /// Interleaving 2: publish commits the release (its CAS reuse path also
    /// touches the blob mtime) BEFORE GC reads the ledger. The test then
    /// backdates the committed blob again so the age gate alone would reap
    /// it; GC with the committed ledger must preserve it via the protected
    /// snapshot and the unlink-site release re-check.
    #[test]
    fn r3_interleave_publish_commits_before_gc_preserves() {
        let schema = TestSchema::new("pr350_r3_il_pub_first");
        let store = schema.store();
        let fx = race_fixture("il_pub_first", 1);

        let pub_lock = crate::gc::acquire_release_gc_lock(&fx.art).expect("publish lock");
        let published = publish_release(&store, &fx.tag, &fx.rel, Some(&fx.build_sha), &fx.art)
            .expect("publish before GC");
        drop(pub_lock);
        assert_blob_intact(&fx.blob, &fx.hex);

        // Re-age the committed blob past retention: survival can only come
        // from the ledger digest protection, not the reuse mtime touch.
        let old = SystemTime::now() - std::time::Duration::from_hours(720);
        let aged = fs::OpenOptions::new().write(true).open(&fx.blob).unwrap();
        aged.set_modified(old).unwrap();
        drop(aged);

        let gc_lock = crate::gc::acquire_release_gc_lock(&fx.art).expect("gc lock");
        let release = store.node_release().unwrap().expect("the committed ledger");
        let refs = ActiveRemoteJobRefs::default();
        let mut warnings = Vec::new();
        let outcome = crate::gc::sweep_artifacts(
            &fx.art,
            &fx.results,
            7,
            true,
            Some(&refs),
            Some(&release),
            SystemTime::now(),
            &mut warnings,
        )
        .expect("gc after the publish commit");
        drop(gc_lock);

        assert!(warnings.is_empty(), "gc warnings: {warnings:?}");
        assert!(
            outcome.pruned_artifacts.is_empty(),
            "the committed release blob is protected even when aged: {:?}",
            outcome.pruned_artifacts
        );
        assert_blob_intact(&fx.blob, &fx.hex);
        assert_eq!(published.seq, release.seq);
    }

    /// R3 P1#2 concurrency regression: twelve rounds of REAL concurrent
    /// publish and GC threads, each running the production lock protocol
    /// (acquire `.release-gc.lock` -> Postgres -> stage/commit or ledger
    /// read + sweep) over a pre-aged expired CAS blob. The flock serializes
    /// the critical sections, so each round is exactly one of the two
    /// interleavings pinned deterministically by the sibling tests; the
    /// invariant must hold after EVERY round: the committed release's CAS
    /// file exists and re-hashes to its ledger digest.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn r3_concurrent_publish_and_gc_never_loses_committed_blob() {
        let schema = TestSchema::new("pr350_r3_lock_race");
        let store = Arc::new(schema.store());
        let rounds = 12u32;

        for round in 0..rounds {
            let fx = race_fixture("lock_race", round);
            let hex = fx.hex.clone();

            // Publish side: the lock is acquired before any Postgres use,
            // matching `release_command`'s Publish arm. Each thread owns its
            // own path/string clones (the flock serializes the sections).
            let publish_store = Arc::clone(&store);
            let publish_art = fx.art.clone();
            let publish_rel = fx.rel.clone();
            let publish_tag = fx.tag.clone();
            let publish_sha = fx.build_sha.clone();
            let publisher = thread::spawn(move || -> Result<(), String> {
                let _lock = crate::gc::acquire_release_gc_lock(&publish_art)?;
                publish_release(
                    &publish_store,
                    &publish_tag,
                    &publish_rel,
                    Some(&publish_sha),
                    &publish_art,
                )?;
                Ok(())
            });

            // GC side: same lock, then the ledger read and the apply sweep,
            // matching `gc::standard_sweeps`'s artifact branch.
            let gc_store = Arc::clone(&store);
            let gc_art = fx.art.clone();
            let gc_results = fx.results.clone();
            let gc = thread::spawn(move || -> Result<(Vec<String>, Vec<String>), String> {
                let _lock = crate::gc::acquire_release_gc_lock(&gc_art)?;
                let release = gc_store.node_release().map_err(|error| error.to_string())?;
                let refs = ActiveRemoteJobRefs::default();
                let mut warnings = Vec::new();
                let outcome = crate::gc::sweep_artifacts(
                    &gc_art,
                    &gc_results,
                    7,
                    true,
                    Some(&refs),
                    release.as_ref(),
                    SystemTime::now(),
                    &mut warnings,
                )?;
                Ok((outcome.pruned_artifacts, warnings))
            });

            publisher
                .join()
                .expect("publisher thread did not panic")
                .expect("publish round succeeds");
            let (_pruned, warnings) = gc
                .join()
                .expect("gc thread did not panic")
                .expect("gc round succeeds");
            assert!(
                warnings.is_empty(),
                "round {round} gc warnings: {warnings:?}"
            );

            // Post-join invariant: this round's committed ledger names the
            // unique digest and the CAS file is present with valid bytes —
            // whether GC unlinked the pre-staged copy first (publish
            // re-staged) or publish committed first (GC preserved).
            let ledger = store
                .node_release()
                .unwrap()
                .unwrap_or_else(|| panic!("round {round}: a release must be committed"));
            assert_eq!(ledger.tag, fx.tag, "round {round} ledger tag");
            assert!(
                ledger
                    .asset_digests()
                    .any(|digest| digest == format!("sha256:{hex}")),
                "round {round} ledger references {hex}: {:?}",
                ledger.assets
            );
            assert_blob_intact(&fx.blob, &hex);
        }
    }
}
