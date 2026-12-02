//! `spawn node release <tag> [--dir <path>] [--build-sha <sha>]` and
//! `spawn node release off` — the owner side of Issue #350's control plane.
//!
//! Publishing a fleet release is a staged, last-write-ledger operation:
//!
//! 1. The release directory holds `SHA256SUMS` (standard `sha256sum`
//!    lines) and the `spawn-node-linux-<arch>` binaries. Every manifest
//!    line is parsed strictly; the Linux node binaries that are actually
//!    present are hashed and checked against the manifest.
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
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use sha2::{Digest as _, Sha256};
use spawn_postgres::{NodeRelease, PostgresStore};

use super::USAGE;
use super::rollout::is_lower_hex_sha;
use crate::open_store;

/// The spawn-node Linux release binaries and their canonical platform keys
/// (thinkseek/spawn-node `scripts/build-release.sh` asset names).
const NODE_BINARIES: &[(&str, &str)] = &[
    ("spawn-node-linux-amd64", "linux/amd64"),
    ("spawn-node-linux-arm64", "linux/arm64"),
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
        if entries.insert(name.to_string(), digest.clone()).is_some() {
            return Err(format!("SHA256SUMS line {line_no} duplicates {name:?}"));
        }
    }
    if entries.is_empty() {
        return Err("SHA256SUMS has no checksum entries".to_string());
    }
    Ok(entries)
}

/// Find the manifest entry for a canonical node binary, accepting the bare
/// name, a leading `./`, or a trailing path component. Returns the manifest
/// name and digest, both borrowed from `sums` (so the caller can join the
/// name onto the release directory without owning it).
fn manifest_entry<'a>(
    sums: &'a BTreeMap<String, String>,
    canonical: &str,
) -> Option<(&'a str, &'a str)> {
    if let Some((name, digest)) = sums.get_key_value(canonical) {
        return Some((name.as_str(), digest.as_str()));
    }
    let dotted = format!("./{canonical}");
    if let Some((name, digest)) = sums.get_key_value(&dotted) {
        return Some((name.as_str(), digest.as_str()));
    }
    let suffix = format!("/{canonical}");
    sums.iter().find_map(|(name, digest)| {
        name.ends_with(&suffix)
            .then_some((name.as_str(), digest.as_str()))
    })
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

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    Ok(hex_encode(&Sha256::digest(&bytes)))
}

/// Atomically stage `source` as `sha256/<hex[..2]>/<hex>` under
/// `artifacts_root`, verifying the content hash equals `hex`. Returns the
/// blob path. An existing correct blob is reused; a symlink or a wrong hash
/// is an error.
fn stage_blob(artifacts_root: &Path, hex: &str, source: &Path) -> Result<PathBuf, String> {
    if !is_lower_hex_sha(hex) || hex.len() != 64 {
        return Err(format!("CAS digest must be sha256:<64 hex>, got {hex:?}"));
    }
    let shard = &hex[..2];
    let shard_dir = artifacts_root.join("sha256").join(shard);
    fs::create_dir_all(&shard_dir)
        .map_err(|error| format!("create {}: {error}", shard_dir.display()))?;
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
        let actual = sha256_file(&blob_path)?;
        if actual != hex {
            return Err(format!(
                "existing CAS blob {} has digest {actual}, expected {hex}",
                blob_path.display()
            ));
        }
        return Ok(blob_path);
    }

    let bytes = fs::read(source)
        .map_err(|error| format!("read release binary {}: {error}", source.display()))?;
    let actual = hex_encode(&Sha256::digest(&bytes));
    if actual != hex {
        return Err(format!(
            "{} SHA-256 {actual} does not match the SHA256SUMS digest {hex}",
            source.display()
        ));
    }

    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = shard_dir.join(format!(".{hex}.tmp-{}-{n}", std::process::id()));
    let staged = (|| -> Result<(), String> {
        let mut file = fs::File::create(&tmp_path)
            .map_err(|error| format!("create {}: {error}", tmp_path.display()))?;
        file.write_all(&bytes)
            .map_err(|error| format!("write {}: {error}", tmp_path.display()))?;
        file.sync_all()
            .map_err(|error| format!("sync {}: {error}", tmp_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(0o644))
                .map_err(|error| format!("chmod {}: {error}", tmp_path.display()))?;
        }
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    // Re-hash the temp file before the atomic publish.
    let staged_hash = sha256_file(&tmp_path)?;
    if staged_hash != hex {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "staged temp {} has digest {staged_hash}, expected {hex}",
            tmp_path.display()
        ));
    }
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

/// Stage every present Linux node binary named in `sums`; returns the
/// platform -> `sha256:<hex>` asset map. A manifest entry whose file is not
/// in the release directory is skipped (the directory may carry only the
/// platform this host builds); a present file that fails verification is an
/// error.
fn stage_release_assets(
    dir: &Path,
    sums: &BTreeMap<String, String>,
    artifacts_root: &Path,
) -> Result<BTreeMap<String, String>, String> {
    let mut assets = BTreeMap::new();
    for (canonical, platform) in NODE_BINARIES {
        let Some((entry_name, digest)) = manifest_entry(sums, canonical) else {
            continue;
        };
        let source = dir.join(entry_name);
        match fs::symlink_metadata(&source) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "refusing symlink release binary {}",
                    source.display()
                ));
            }
            Ok(meta) if meta.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("stat {}: {error}", source.display())),
        }
        stage_blob(artifacts_root, digest, &source)?;
        assets.insert((*platform).to_string(), format!("sha256:{digest}"));
    }
    if assets.is_empty() {
        return Err(format!(
            "no present spawn-node Linux binary with a SHA256SUMS entry under {} \
             (expected spawn-node-linux-amd64 and/or spawn-node-linux-arm64)",
            dir.display()
        ));
    }
    Ok(assets)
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
/// `<dir>/RELEASE.json` (`build_sha`), then the native amd64 binary's
/// `version` output.
fn resolve_build_sha(dir: &Path, explicit: Option<&str>) -> Result<String, String> {
    if let Some(sha) = explicit {
        validate_build_sha(sha)?;
        return Ok(sha.to_string());
    }
    let json_path = dir.join("RELEASE.json");
    match fs::read_to_string(&json_path) {
        Ok(raw) => {
            let value: Value = serde_json::from_str(&raw)
                .map_err(|error| format!("{} is not valid JSON: {error}", json_path.display()))?;
            let sha = value
                .get("build_sha")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{} has no string \"build_sha\"", json_path.display()))?;
            validate_build_sha(sha)?;
            return Ok(sha.to_string());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("read {}: {error}", json_path.display())),
    }
    read_native_version_build_sha(dir)
}

/// Run `<dir>/spawn-node-linux-amd64 version` and parse its commit SHA.
fn read_native_version_build_sha(dir: &Path) -> Result<String, String> {
    let binary = dir.join("spawn-node-linux-amd64");
    let output = Command::new(&binary)
        .arg("version")
        .output()
        .map_err(|error| {
            format!(
                "run {} version: {error} (pass --build-sha <sha> to name the release commit)",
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

/// Stage the release directory's assets and write the ledger row LAST.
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
    if !dir.is_dir() {
        return Err(format!(
            "release directory {} is not a directory",
            dir.display()
        ));
    }
    let sums_path = dir.join("SHA256SUMS");
    let sums_text = fs::read_to_string(&sums_path)
        .map_err(|error| format!("read {}: {error}", sums_path.display()))?;
    let sums = parse_sha256sums(&sums_text)?;
    // Resolve the build SHA before touching the store; staging follows, and
    // the ledger write is the final step.
    let sha = resolve_build_sha(dir, build_sha)?;
    fs::create_dir_all(artifacts_root).map_err(|error| {
        format!(
            "create artifacts root {}: {error}",
            artifacts_root.display()
        )
    })?;
    let assets = stage_release_assets(dir, &sums, artifacts_root)?;
    store
        .set_node_release(tag, &sha, &assets)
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
            let store = open_store()?;
            let dir_path = match dir {
                Some(path) => PathBuf::from(path),
                None => std::env::current_dir()
                    .map_err(|error| format!("current working directory: {error}"))?,
            };
            let artifacts_root = resolve_artifacts_dir()?;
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

    use super::*;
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

    /// Build a release directory with two fake Linux binaries and a
    /// SHA256SUMS; the arm64 file is omitted from disk to exercise the
    /// skip-present-only rule (its manifest line stays).
    fn fake_release_dir(with_arm64_file: bool) -> (TempDir, String, String) {
        let dir = TempDir::new("rel");
        let amd64_bytes = b"fake spawn-node linux/amd64 binary contents\n";
        let arm64_bytes = b"fake spawn-node linux/arm64 binary contents\n";
        fs::write(dir.path().join("spawn-node-linux-amd64"), amd64_bytes).unwrap();
        let amd64_hex = sha256_hex(amd64_bytes);
        let arm64_hex = sha256_hex(arm64_bytes);
        // The manifest always names both platforms; when `with_arm64_file` is
        // false the arm64 file is simply absent and staging must skip it.
        let sums = format!(
            "{amd64_hex}  spawn-node-linux-amd64\n{arm64_hex}  spawn-node-linux-arm64\n\
             f7c42eccee7f185918f7c061129043471862333f214528a6bb97b0edf78f84e8  spawn-node-darwin-arm64\n"
        );
        if with_arm64_file {
            fs::write(dir.path().join("spawn-node-linux-arm64"), arm64_bytes).unwrap();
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

        let assets = stage_release_assets(rel.path(), &sums, artifacts.path()).unwrap();
        // Only the present amd64 binary is staged; the absent arm64 is skipped.
        assert_eq!(
            assets,
            BTreeMap::from([("linux/amd64".to_string(), format!("sha256:{amd64_hex}"))])
        );
        let blob = artifacts
            .path()
            .join("sha256")
            .join(&amd64_hex[..2])
            .join(&amd64_hex);
        assert!(blob.is_file(), "CAS blob at {}", blob.display());
        assert_eq!(sha256_file(&blob).unwrap(), amd64_hex);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&blob).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644, "blob mode {mode:o}");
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
        // Republish: the existing correct blob is reused, no error.
        let again = stage_release_assets(rel.path(), &sums, artifacts.path()).unwrap();
        assert_eq!(again, assets);

        // With the arm64 file present too, both platforms are published.
        let arm_bytes = b"fake spawn-node linux/arm64 binary contents\n";
        fs::write(rel.path().join("spawn-node-linux-arm64"), arm_bytes).unwrap();
        let assets_both = stage_release_assets(rel.path(), &sums, artifacts.path()).unwrap();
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
        let error = stage_release_assets(rel.path(), &sums, artifacts.path()).unwrap_err();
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
    fn build_sha_resolution_order_is_flag_release_json_then_version() {
        let dir = TempDir::new("sha-resolve");
        let flag_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            resolve_build_sha(dir.path(), Some(flag_sha)).unwrap(),
            flag_sha
        );
        // Explicit flag is validated even when the dir is empty.
        assert!(resolve_build_sha(dir.path(), Some("nope")).is_err());

        let json_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        fs::write(
            dir.path().join("RELEASE.json"),
            format!(r#"{{"tag":"v0.7.0","build_sha":"{json_sha}"}}"#),
        )
        .unwrap();
        assert_eq!(resolve_build_sha(dir.path(), None).unwrap(), json_sha);
        // A malformed RELEASE.json is a hard error, not a silent fallback.
        fs::write(dir.path().join("RELEASE.json"), "{not json").unwrap();
        assert!(resolve_build_sha(dir.path(), None).is_err());
        fs::write(dir.path().join("RELEASE.json"), r#"{"tag":"v0.7.0"}"#).unwrap();
        assert!(resolve_build_sha(dir.path(), None).is_err());

        // No RELEASE.json: the native version script is parsed.
        fs::remove_file(dir.path().join("RELEASE.json")).unwrap();
        let commit = "5a578ace6ae29d9cde45d9826d029e0f713efd34";
        let script = format!("#!/bin/sh\necho \"spawn-node 0.1.7 {commit}\"\n");
        let bin = dir.path().join("spawn-node-linux-amd64");
        fs::write(&bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(resolve_build_sha(dir.path(), None).unwrap(), commit);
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
}
