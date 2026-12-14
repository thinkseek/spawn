//! `spawn node release <tag> [--dir <path>] [--build-sha <sha>]` and `spawn node release off`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use spawn_postgres::{NodeRelease, PostgresStore};

use super::USAGE;
use super::rollout::is_lower_hex_sha;
use crate::open_store;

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

#[cfg(unix)]
fn nofollow_flags() -> i32 {
    rustix::fs::OFlags::NOFOLLOW.bits().cast_signed()
}

#[cfg(unix)]
fn manifest_open_flags() -> i32 {
    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReleaseArgs {
    Off,
    Publish {
        tag: String,
        dir: Option<String>,
        build_sha: Option<String>,
    },
}

pub(super) fn valid_tag(tag: &str) -> bool {
    let body = tag.strip_prefix('v').unwrap_or(tag);
    (1..=64).contains(&body.len())
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(super) fn validate_build_sha(sha: &str) -> Result<(), String> {
    if is_lower_hex_sha(sha) {
        Ok(())
    } else {
        Err(format!("build SHA {sha:?} must be 7..=64 lowercase hex"))
    }
}

pub(super) fn parse_release_args(words: &[String]) -> Result<ReleaseArgs, String> {
    let (first, rest) = words.split_first().ok_or_else(|| USAGE.to_string())?;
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
            "release tag {first:?} must be 1..=64 letters, digits, dots, dashes or underscores, with one optional leading `v`\n{USAGE}"
        ));
    }
    let (mut dir, mut build_sha, mut it) = (None, None, rest.iter());
    while let Some(flag) = it.next() {
        let val = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
        let slot = match flag.as_str() {
            "--dir" => &mut dir,
            "--build-sha" => &mut build_sha,
            _ => return Err(format!("unexpected argument {flag}\n{USAGE}")),
        };
        if slot.replace(val.clone()).is_some() {
            return Err(format!("{flag} given twice\n{USAGE}"));
        }
    }
    if let Some(sha) = &build_sha {
        validate_build_sha(sha)?;
    }
    Ok(ReleaseArgs::Publish {
        tag: first.clone(),
        dir,
        build_sha,
    })
}

pub(super) fn parse_sha256sums(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut entries = BTreeMap::new();
    for (idx, line) in text.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let ln = idx + 1;
        let b = line.as_bytes();
        if b.len() < 66 {
            return Err(format!("SHA256SUMS line {ln} is too short: {line:?}"));
        }
        let digest = std::str::from_utf8(&b[..64])
            .map_err(|_| format!("SHA256SUMS line {ln} has a non-ASCII digest"))?;
        if !digest.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(format!("SHA256SUMS line {ln} has a non-hex digest"));
        }
        if b[64] != b' ' || !matches!(b[65], b' ' | b'*') {
            return Err(format!(
                "SHA256SUMS line {ln} lacks the sha256sum separator: {line:?}"
            ));
        }
        let name = &line[66..];
        if name.is_empty() {
            return Err(format!("SHA256SUMS line {ln} has an empty file name"));
        }
        if entries
            .insert(name.to_string(), digest.to_ascii_lowercase())
            .is_some()
        {
            return Err(format!("SHA256SUMS line {ln} duplicates {name:?}"));
        }
    }
    if entries.is_empty() {
        return Err("SHA256SUMS has no checksum entries".to_string());
    }
    Ok(entries)
}

fn strict_manifest_entry<'a>(
    sums: &'a BTreeMap<String, String>,
    canonical: &str,
) -> Result<Option<(&'a str, &'a str)>, String> {
    let (dotted, suffix, backslash) = (
        format!("./{canonical}"),
        format!("/{canonical}"),
        format!("\\{canonical}"),
    );
    for name in sums.keys() {
        if name == canonical || name == &dotted {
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
                 (only {canonical:?} or ./{canonical:?} is accepted; paths, traversal and backslashes are refused)"
            ));
        }
    }
    Ok(sums
        .get_key_value(canonical)
        .or_else(|| sums.get_key_value(&dotted))
        .map(|(k, v)| (k.as_str(), v.as_str())))
}

fn ensure_real_dir(path: &Path, label: &str) -> Result<PathBuf, String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("stat {label} {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "{label} {} is a symlink; symlinked release/artifact directories are refused",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!("{label} {} is not a directory", path.display()));
    }
    let mut cur = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().map_err(|e| format!("current directory: {e}"))?
    };
    for comp in path.components() {
        match comp {
            Component::RootDir => cur = PathBuf::from("/"),
            Component::Prefix(_) => {
                return Err(format!(
                    "{label} path {} contains a Windows prefix component; only POSIX paths are accepted",
                    path.display()
                ));
            }
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(part) => {
                cur.push(part);
                let pm = fs::symlink_metadata(&cur)
                    .map_err(|e| format!("stat path component {}: {e}", cur.display()))?;
                if pm.file_type().is_symlink() {
                    return Err(format!(
                        "{label} path component {} is a symlink; symlinks along the path are refused",
                        cur.display()
                    ));
                }
                if !pm.is_dir() {
                    return Err(format!(
                        "{label} path component {} is not a directory",
                        cur.display()
                    ));
                }
            }
        }
    }
    let canonical = fs::canonicalize(path)
        .map_err(|e| format!("canonicalize {label} {}: {e}", path.display()))?;
    if canonical != path {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("current directory: {e}"))?
                .join(path)
        };
        let abs = fs::canonicalize(&abs)
            .map_err(|e| format!("canonicalize {label} {}: {e}", abs.display()))?;
        if canonical != abs {
            return Err(format!(
                "{label} {} resolves through an unexpected path {}",
                path.display(),
                canonical.display()
            ));
        }
    }
    Ok(path.to_path_buf())
}

fn open_regular_no_follow(path: &Path) -> Result<fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nofollow_flags())
        .open(path)
        .map_err(|e| format!("open {} with O_NOFOLLOW: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{} is not a regular non-symlink file",
            path.display()
        ));
    }
    Ok(file)
}

fn read_manifest_no_follow(path: &Path) -> Result<Option<String>, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(manifest_open_flags())
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open {} with O_NOFOLLOW: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "{} is not a regular non-symlink manifest",
            path.display()
        ));
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(Some(text))
}

fn validate_release_json_keys(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            for (k, child) in map {
                if k.contains('/') {
                    return Err(format!(
                        "RELEASE.json key {k:?} must not contain '/' (manifest keys are flat)"
                    ));
                }
                validate_release_json_keys(child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                validate_release_json_keys(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hash_open_file(file: &mut fs::File) -> Result<String, String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek hash input: {e}"))?;
    let (mut hasher, mut chunk) = (Sha256::new(), vec![0u8; 1 << 16]);
    loop {
        let n = file
            .read(&mut chunk)
            .map_err(|e| format!("read hash input: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&chunk[..n]);
    }
    Ok(hex_encode(&hasher.finalize()))
}

fn create_temp_blob(shard_dir: &Path, hex: &str) -> Result<(PathBuf, fs::File), String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut last_err = None;
    for attempt in 0..16u32 {
        let tmp = shard_dir.join(format!(
            ".{hex}.tmp-{}-{n}-{nanos:x}-{attempt}",
            std::process::id()
        ));
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .custom_flags(nofollow_flags())
            .open(&tmp)
        {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(format!("create temp blob {}: {e}", tmp.display())),
        }
    }
    Err(format!(
        "could not create a unique temp blob under {} after 16 attempts: {last_err:?}",
        shard_dir.display()
    ))
}

fn ensure_executable_no_follow(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;
    let file = open_regular_no_follow(path)?;
    let mode = file
        .metadata()
        .map_err(|e| format!("fstat {}: {e}", path.display()))?
        .permissions()
        .mode();
    file.set_permissions(fs::Permissions::from_mode(mode | 0o100))
        .map_err(|e| format!("chmod +x {}: {e}", path.display()))
}

fn resolve_artifacts_dir() -> Result<PathBuf, String> {
    for (env, join_sub) in [(ARTIFACTS_ENV, false), (RSI_DIR_ENV, true)] {
        if let Some(raw) = crate::config::env_value(env) {
            let p = PathBuf::from(raw.trim());
            if !p.is_absolute() {
                return Err(format!("{env} must be an absolute path: {}", p.display()));
            }
            return Ok(if join_sub {
                p.join(ARTIFACTS_DIRNAME)
            } else {
                p
            });
        }
    }
    crate::config::home_dir()
        .map(|h| h.join(DEFAULT_RSI_REL).join(ARTIFACTS_DIRNAME))
        .ok_or_else(|| format!("HOME or {ARTIFACTS_ENV} is required to stage release artifacts"))
}

fn ensure_dir_step(path: &Path, label: &str) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    ensure_real_dir(path, label)?;
    Ok(())
}

fn stage_blob(
    artifacts_root: &Path,
    hex: &str,
    source: &Path,
    source_mode: u32,
) -> Result<PathBuf, String> {
    if !is_lower_hex_sha(hex) || hex.len() != 64 {
        return Err(format!("CAS digest must be sha256:<64 hex>, got {hex:?}"));
    }
    let algo_dir = artifacts_root.join("sha256");
    let shard_dir = algo_dir.join(&hex[..2]);
    ensure_dir_step(artifacts_root, "artifacts root")?;
    ensure_dir_step(&algo_dir, "CAS sha256 directory")?;
    ensure_dir_step(&shard_dir, "CAS shard directory")?;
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
        let mut blob = open_regular_no_follow(&blob_path)?;
        let actual = hash_open_file(&mut blob)?;
        if actual != hex {
            return Err(format!(
                "existing CAS blob {} has digest {actual}, expected {hex}",
                blob_path.display()
            ));
        }
        blob.set_modified(SystemTime::now())
            .map_err(|e| format!("touch reused CAS blob {}: {e}", blob_path.display()))?;
        return Ok(blob_path);
    }

    let mut src = open_regular_no_follow(source)?;
    let actual = hash_open_file(&mut src)?;
    if actual != hex {
        return Err(format!(
            "{} SHA-256 {actual} does not match the SHA256SUMS digest {hex}",
            source.display()
        ));
    }
    src.seek(SeekFrom::Start(0))
        .map_err(|e| format!("rewind release binary {}: {e}", source.display()))?;

    let (tmp_path, mut tmp_file) = create_temp_blob(&shard_dir, hex)?;
    let mut copy = || -> Result<(), String> {
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = src
                .read(&mut buf)
                .map_err(|e| format!("read release binary {}: {e}", source.display()))?;
            if n == 0 {
                break;
            }
            tmp_file
                .write_all(&buf[..n])
                .map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
        }
        tmp_file
            .sync_all()
            .map_err(|e| format!("sync {}: {e}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            tmp_file
                .set_permissions(fs::Permissions::from_mode(source_mode & 0o777))
                .map_err(|e| format!("chmod {}: {e}", tmp_path.display()))?;
        }
        Ok(())
    };
    if let Err(e) = copy() {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    let staged_hash = hash_open_file(&mut tmp_file)?;
    if staged_hash != hex {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "staged temp {} has digest {staged_hash}, expected {hex}",
            tmp_path.display()
        ));
    }
    drop(tmp_file);
    fs::rename(&tmp_path, &blob_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            blob_path.display()
        )
    })?;
    #[cfg(unix)]
    fs::File::open(&shard_dir)
        .map_err(|e| format!("open dir {} for fsync: {e}", shard_dir.display()))?
        .sync_all()
        .map_err(|e| format!("fsync dir {}: {e}", shard_dir.display()))?;
    Ok(blob_path)
}

#[derive(Debug)]
pub(super) struct PreparedRelease {
    pub assets: BTreeMap<String, String>,
    pub amd64_staged: Option<PathBuf>,
}

pub(super) fn prepare_release(
    dir: &Path,
    sums: &BTreeMap<String, String>,
    artifacts_root: &Path,
) -> Result<PreparedRelease, String> {
    let real_dir = ensure_real_dir(dir, "release directory")?;
    ensure_dir_step(artifacts_root, "artifacts root")?;
    let (mut assets, mut amd64_staged) = (BTreeMap::new(), None);
    for (canonical, platform) in NODE_BINARIES {
        let Some((entry_name, digest)) = strict_manifest_entry(sums, canonical)? else {
            continue;
        };
        let source = real_dir.join(entry_name);
        let meta = fs::symlink_metadata(&source)
            .map_err(|e| format!("stat release binary {}: {e}", source.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink release binary {}",
                source.display()
            ));
        }
        if !meta.is_file() {
            return Err(format!(
                "release binary {} is not a regular file",
                source.display()
            ));
        }
        ensure_real_dir(
            source.parent().unwrap_or(real_dir.as_path()),
            "release binary directory",
        )?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt as _;
            meta.permissions().mode()
        };
        #[cfg(not(unix))]
        let mode = 0o644;
        let staged = stage_blob(artifacts_root, digest, &source, mode)?;
        if *canonical == "spawn-node-linux-amd64" {
            ensure_executable_no_follow(&staged)?;
            amd64_staged = Some(staged);
        }
        assets.insert((*platform).to_string(), format!("sha256:{digest}"));
    }
    if assets.is_empty() {
        return Err(format!(
            "no spawn-node binary with an exact SHA256SUMS entry under {} (expected spawn-node-linux-amd64, spawn-node-linux-arm64 and/or spawn-node-darwin-arm64)",
            real_dir.display()
        ));
    }
    Ok(PreparedRelease {
        assets,
        amd64_staged,
    })
}

pub(super) fn parse_version_build_sha(stdout: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stdout)
        .split_whitespace()
        .filter(|t| is_lower_hex_sha(t))
        .map(str::to_string)
        .max_by_key(String::len)
}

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
    if let Some(raw) = read_manifest_no_follow(&json_path)? {
        let value: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("{} is not valid JSON: {e}", json_path.display()))?;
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
            "no verified staged spawn-node-linux-amd64 blob to run `version`; pass --build-sha <sha> or provide RELEASE.json in {}",
            dir.display()
        )
    })?;
    let out = Command::new(staged).arg("version").output().map_err(|e| {
        format!(
            "run verified staged binary {} version: {e} (pass --build-sha <sha> to name the release commit)",
            staged.display()
        )
    })?;
    if !out.status.success() {
        return Err(format!(
            "{} version exited {}: {}",
            staged.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_version_build_sha(&out.stdout).ok_or_else(|| {
        format!(
            "could not parse a 7..=64 lowercase hex build SHA from `{} version`; pass --build-sha",
            staged.display()
        )
    })
}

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
    let sums_text = read_manifest_no_follow(&sums_path)?
        .ok_or_else(|| format!("missing {}", sums_path.display()))?;
    let sums = parse_sha256sums(&sums_text)?;
    let prepared = prepare_release(&real_dir, &sums, artifacts_root)?;
    let sha = resolve_build_sha(&real_dir, build_sha, prepared.amd64_staged.as_deref())?;
    store
        .set_node_release(tag, &sha, &prepared.assets)
        .map_err(|e| e.to_string())
}

pub(super) fn release_command(words: &[String]) -> Result<i32, String> {
    match parse_release_args(words)? {
        ReleaseArgs::Off => {
            match open_store()?
                .clear_node_release()
                .map_err(|e| e.to_string())?
            {
                Some(seq) => println!(
                    "node release: disarmed active release seq {seq} (no release is offered; the monotonic sequence is not reset)"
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
                Some(p) => PathBuf::from(p),
                None => std::env::current_dir()
                    .map_err(|e| format!("current working directory: {e}"))?,
            };
            let artifacts_root = resolve_artifacts_dir()?;
            let _lock = crate::gc::acquire_release_gc_lock(&artifacts_root)?;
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
                "the gateway offers this release to matching nodes one at a time; `spawn node release off` disarms it"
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
