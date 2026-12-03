//! Multi-project plugin registry and the stage execution seam.
//!
//! Plugins are loaded **at run time from a directory** — no recompilation and
//! no new crate dependencies. Three plugin kinds are supported:
//!
//! * [`PluginKind::Executable`] — a regular file with the Unix execute bit;
//!   its resolved path must stay inside the plugin directory (symlink escapes
//!   are resolved via `canonicalize` and rejected);
//! * [`PluginKind::GateSpec`] — a regular shell script interpreted by `sh`;
//! * [`PluginKind::HttpJudge`] — a typed HTTP(S) endpoint declaration,
//!   validated against scheme/SSRF rules at load time. The local kernel
//!   records such stages as [`super::policy::StageVerdict::CannotJudge`]
//!   rather than performing network judging itself.
//!
//! Optional SHA-256 pins are verified by streaming the entrypoint through
//! the workspace `sha2` crate. [`PluginRegistry::reload_if_changed`] provides
//! snapshot-based hot reload; the CLI additionally constructs a fresh
//! registry per `pipeline-run` invocation, so swapping a plugin file between
//! runs is reflected immediately.
//!
//! Execution goes through the clean [`StageExecutor`] trait.
//! [`SubprocessStageExecutor`] runs `sandbox: none` stages as a direct
//! confined `Command` in the per-stage temp work directory and routes
//! `build`/`strict` stages through the trusted `spawn-sandbox`
//! [`BwrapBackend`] profile planner.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::Serialize;
use sha2::{Digest, Sha256};
use spawn_sandbox::{BwrapBackend, MountSpec, SandboxBackend, SandboxProfile};
use thiserror::Error;

use super::ir::{PluginDefIr, PluginKind, SandboxLevel};

/// Default per-stream captured-output cap (256 KiB). Output beyond the cap
/// is drained and discarded so a chatty process can never block on a pipe.
pub const DEFAULT_CAPTURE_LIMIT_BYTES: usize = 256 * 1024;

/// Maximum time to wait for pipe-drain reader threads after the child has
/// been reaped and its process group killed. Bounds total capture wall time
/// even if an unkilled descendant holds a pipe fd open.
const DRAIN_JOIN_GRACE: Duration = Duration::from_millis(800);

/// Errors raised while loading or reloading the plugin registry.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PluginError {
    /// The plugin directory could not be read.
    #[error("plugin directory `{dir}` is not readable: {detail}")]
    DirectoryUnreadable {
        /// The requested plugin directory.
        dir: PathBuf,
        /// Underlying IO error text.
        detail: String,
    },
    /// A plugin entrypoint escapes the plugin directory via `..` or a
    /// symlink.
    #[error("plugin `{name}` entrypoint `{entrypoint}` escapes plugin directory `{dir}`")]
    Escape {
        /// Plugin name.
        name: String,
        /// Declared entrypoint.
        entrypoint: String,
        /// Canonical plugin directory.
        dir: PathBuf,
    },
    /// The entrypoint does not resolve to a regular file.
    #[error("plugin `{name}` entrypoint `{entrypoint}` is not a regular file")]
    NotFile {
        /// Plugin name.
        name: String,
        /// Declared entrypoint.
        entrypoint: String,
    },
    /// An `executable` plugin lacks any execute permission bit.
    #[error("plugin `{name}` entrypoint `{entrypoint}` is not executable (set an execute bit)")]
    NotExecutable {
        /// Plugin name.
        name: String,
        /// Declared entrypoint.
        entrypoint: String,
    },
    /// A pinned SHA-256 did not match the entrypoint contents.
    #[error(
        "plugin `{name}` sha256 mismatch for `{entrypoint}`: pinned {expected}, actual {actual}"
    )]
    ShaMismatch {
        /// Plugin name.
        name: String,
        /// Entrypoint display path.
        entrypoint: String,
        /// Pinned digest (lowercase hex).
        expected: String,
        /// Observed digest (lowercase hex).
        actual: String,
    },
    /// An `http_judge` endpoint failed scheme/SSRF validation.
    #[error("http_judge plugin `{name}` endpoint `{endpoint}` rejected: {reason}")]
    HttpEndpoint {
        /// Plugin name.
        name: String,
        /// Declared endpoint.
        endpoint: String,
        /// Rejection reason.
        reason: String,
    },
    /// A plugin name referenced by an action is not in the registry.
    #[error("plugin `{name}` is not loaded in registry `{dir}`")]
    NotFound {
        /// Missing plugin name.
        name: String,
        /// Registry directory.
        dir: PathBuf,
    },
    /// A hot reload failed after the registry was previously valid.
    #[error("hot reload of plugin registry `{dir}` failed: {detail}")]
    Reload {
        /// Registry directory.
        dir: PathBuf,
        /// Failure detail.
        detail: String,
    },
    /// Writing/chmodding an immutable sealed snapshot failed.
    #[error("plugin `{name}` snapshot sealing failed: {detail}")]
    SnapshotWrite {
        /// Plugin name (or `<registry>` for the snapshot root).
        name: String,
        /// Underlying IO error text.
        detail: String,
    },
}

/// Snapshot integrity fingerprint for one loaded plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSnapshot {
    /// Canonical resolved entrypoint path (URL for HTTP judges).
    pub location: String,
    /// Observed SHA-256 of file contents (`None` for HTTP judges).
    pub sha256: Option<String>,
    /// Entrypoint length in bytes.
    pub len: u64,
    /// Last-modified time as nanoseconds since the Unix epoch when available.
    pub modified_ns: Option<i128>,
}

/// A plugin successfully loaded and verified from the registry directory.
#[derive(Debug, Clone)]
pub struct LoadedPlugin {
    /// The original IR declaration.
    pub def: PluginDefIr,
    /// Plugin name (mirrors `def.name` for convenient access).
    pub name: String,
    /// Plugin kind.
    pub kind: PluginKind,
    /// Immutable sealed snapshot path that MUST be executed/bound for file
    /// plugins; `None` for `http_judge`. The mutable source path in
    /// `--plugin-dir` is never reopened after loading.
    pub path: Option<PathBuf>,
    /// Observed content SHA-256 for file plugins.
    pub sha256: Option<String>,
    /// Integrity snapshot used by hot reload.
    pub snapshot: PluginSnapshot,
}

impl LoadedPlugin {
    /// Stable fingerprint line for change detection.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            self.name,
            self.snapshot.location,
            self.snapshot.sha256.clone().unwrap_or_default(),
            self.snapshot.len,
            self.snapshot
                .modified_ns
                .map_or_else(String::new, |v| v.to_string())
        )
    }
}

/// Runtime plugin registry: owns the resolved plugin source directory and a
/// private `0700` directory of immutable sealed plugin snapshots.
///
/// Every file plugin is read once from an opened handle (`fstat` on that
/// handle for type/execute bits), SHA-verified against the bytes read, and
/// copied into the snapshot directory with mode `0500` (executable) or
/// `0400` (`gate_spec`). Execution and sandbox binds reference only the
/// snapshot path, so a concurrent swap of the mutable source file cannot
/// change what runs (TOCTOU-free). The snapshot root is removed on [`Drop`].
#[derive(Debug)]
pub struct PluginRegistry {
    /// Canonical operator-supplied plugin source directory (used for reload).
    plugin_dir: PathBuf,
    /// Private immutable snapshot root (mode `0700`).
    snapshot_dir: PathBuf,
    defs: Vec<PluginDefIr>,
    plugins: BTreeMap<String, LoadedPlugin>,
}

impl Drop for PluginRegistry {
    fn drop(&mut self) {
        // Rust-side recursive removal of the registry's own private snapshot
        // root only; this is not a shell `rm -rf` and never touches the
        // operator plugin directory.
        let _ = fs::remove_dir_all(&self.snapshot_dir);
    }
}

impl PluginRegistry {
    /// Load every declared plugin from `plugin_dir`, verifying confinement,
    /// execute bits, and SHA pins, and sealing immutable snapshots.
    ///
    /// # Errors
    ///
    /// Returns the first [`PluginError`] encountered; loading is all-or-nothing
    /// so a tampered or escaping plugin never yields a partial registry.
    pub fn load_from_dir(plugin_dir: &Path, defs: &[PluginDefIr]) -> Result<Self, PluginError> {
        let canonical_dir =
            fs::canonicalize(plugin_dir).map_err(|err| PluginError::DirectoryUnreadable {
                dir: plugin_dir.to_path_buf(),
                detail: err.to_string(),
            })?;
        if !canonical_dir.is_dir() {
            return Err(PluginError::DirectoryUnreadable {
                dir: plugin_dir.to_path_buf(),
                detail: "path is not a directory".to_string(),
            });
        }
        let snapshot_dir = create_snapshot_root()?;
        let mut plugins = BTreeMap::new();
        for def in defs {
            let loaded = load_one(&canonical_dir, &snapshot_dir, def)?;
            plugins.insert(def.name.clone(), loaded);
        }
        Ok(Self {
            plugin_dir: canonical_dir,
            snapshot_dir,
            defs: defs.to_vec(),
            plugins,
        })
    }

    /// An empty registry for pipelines that declare no plugins.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            plugin_dir: PathBuf::from("."),
            // No snapshot root is created; Drop's remove_dir_all on an empty
            // path is a harmless no-op error.
            snapshot_dir: PathBuf::new(),
            defs: Vec::new(),
            plugins: BTreeMap::new(),
        }
    }

    /// The canonical plugin source directory.
    #[must_use]
    pub fn plugin_dir(&self) -> &Path {
        &self.plugin_dir
    }

    /// The private immutable snapshot root that execution/binds must use.
    #[must_use]
    pub fn snapshot_dir(&self) -> &Path {
        &self.snapshot_dir
    }

    /// Look up a loaded plugin by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&LoadedPlugin> {
        self.plugins.get(name)
    }

    /// All loaded plugins in name order.
    pub fn plugins(&self) -> impl Iterator<Item = &LoadedPlugin> {
        self.plugins.values()
    }

    /// Combined snapshot fingerprint of every loaded plugin.
    #[must_use]
    pub fn snapshot_fingerprint(&self) -> String {
        let mut lines: Vec<String> = self
            .plugins
            .values()
            .map(LoadedPlugin::fingerprint)
            .collect();
        lines.sort();
        lines.join("\n")
    }

    /// Re-scan the plugin source directory and atomically replace the loaded
    /// set when any entrypoint content/metadata changed.
    ///
    /// Returns `Ok(true)` when the registry was refreshed, `Ok(false)` when
    /// the snapshot is unchanged. A failed rebuild leaves `self` (and its
    /// previous immutable snapshots) fully intact because the fresh registry
    /// is built and verified before assignment; the fresh registry's own
    /// snapshot root is cleaned up by its [`Drop`] when it is discarded.
    ///
    /// # Errors
    ///
    /// Returns [`PluginError::Reload`] if the fresh scan fails verification.
    pub fn reload_if_changed(&mut self) -> Result<bool, PluginError> {
        let fresh = Self::load_from_dir(&self.plugin_dir, &self.defs).map_err(|source| {
            PluginError::Reload {
                dir: self.plugin_dir.clone(),
                detail: source.to_string(),
            }
        })?;
        if fresh.snapshot_fingerprint() == self.snapshot_fingerprint() {
            return Ok(false);
        }
        *self = fresh;
        Ok(true)
    }
}

/// Create the registry-private snapshot root under the system temp directory
/// with mode `0700` (only the owner may traverse/read it).
fn create_snapshot_root() -> Result<PathBuf, PluginError> {
    use std::os::unix::fs::PermissionsExt;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let root = std::env::temp_dir().join(format!(
        "spawn-w4-plugin-snap-{}-{}-{}",
        std::process::id(),
        nanos,
        SNAPSHOT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    fs::create_dir_all(&root).map_err(|err| PluginError::SnapshotWrite {
        name: "<registry>".to_string(),
        detail: format!("create snapshot root {}: {err}", root.display()),
    })?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).map_err(|err| {
        PluginError::SnapshotWrite {
            name: "<registry>".to_string(),
            detail: format!("chmod 0700 snapshot root {}: {err}", root.display()),
        }
    })?;
    Ok(root)
}

/// Process-wide sequence for unique snapshot root names.
static SNAPSHOT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Sanitize a plugin name for use as a snapshot file component.
fn sanitize_snapshot_component(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Load and verify a single plugin declaration against the canonical source
/// dir, then seal an immutable copy inside `snapshot_dir`.
#[allow(clippy::too_many_lines)] // one ordered load/seal arm per plugin kind
fn load_one(
    plugin_dir: &Path,
    snapshot_dir: &Path,
    def: &PluginDefIr,
) -> Result<LoadedPlugin, PluginError> {
    use std::os::unix::fs::PermissionsExt;
    match def.kind {
        PluginKind::HttpJudge => {
            validate_http_judge_endpoint(&def.name, &def.entrypoint)?;
            if def.sha256.is_some() {
                // A SHA pin for a remote endpoint cannot be verified from the
                // local directory; fail closed rather than silently ignoring.
                return Err(PluginError::HttpEndpoint {
                    name: def.name.clone(),
                    endpoint: def.entrypoint.clone(),
                    reason: "http_judge plugins cannot carry a local sha256 pin".to_string(),
                });
            }
            Ok(LoadedPlugin {
                def: def.clone(),
                name: def.name.clone(),
                kind: def.kind,
                path: None,
                sha256: None,
                snapshot: PluginSnapshot {
                    location: def.entrypoint.clone(),
                    sha256: None,
                    len: 0,
                    modified_ns: None,
                },
            })
        }
        PluginKind::Executable | PluginKind::GateSpec => {
            let joined = plugin_dir.join(&def.entrypoint);
            // Resolve the source path for the confinement check (resolves
            // symlinks and `..`; the IR validator already forbids literal
            // traversal, but a symlink inside the dir may point outside).
            let canonical = fs::canonicalize(&joined).map_err(|_| PluginError::NotFile {
                name: def.name.clone(),
                entrypoint: def.entrypoint.clone(),
            })?;
            if !canonical.starts_with(plugin_dir) {
                return Err(PluginError::Escape {
                    name: def.name.clone(),
                    entrypoint: def.entrypoint.clone(),
                    dir: plugin_dir.to_path_buf(),
                });
            }
            // Open the source handle ONCE and derive every property from that
            // handle (fstat + read), so a swap after the confinement check
            // cannot change what is verified or sealed.
            let file = fs::File::open(&canonical).map_err(|_| PluginError::NotFile {
                name: def.name.clone(),
                entrypoint: def.entrypoint.clone(),
            })?;
            let metadata = file.metadata().map_err(|_| PluginError::NotFile {
                name: def.name.clone(),
                entrypoint: def.entrypoint.clone(),
            })?;
            if !metadata.is_file() {
                return Err(PluginError::NotFile {
                    name: def.name.clone(),
                    entrypoint: def.entrypoint.clone(),
                });
            }
            let source_mode = metadata.permissions().mode();
            if def.kind == PluginKind::Executable && source_mode & 0o111 == 0 {
                return Err(PluginError::NotExecutable {
                    name: def.name.clone(),
                    entrypoint: def.entrypoint.clone(),
                });
            }
            // Read all bytes from the single handle and hash the bytes read.
            let mut bytes = Vec::new();
            let mut handle = &file;
            handle
                .read_to_end(&mut bytes)
                .map_err(|err| PluginError::DirectoryUnreadable {
                    dir: canonical.clone(),
                    detail: err.to_string(),
                })?;
            let actual_sha = sha256_hex(&bytes);
            if let Some(pinned) = &def.sha256 {
                let expected = pinned.to_ascii_lowercase();
                if expected != actual_sha {
                    return Err(PluginError::ShaMismatch {
                        name: def.name.clone(),
                        entrypoint: def.entrypoint.clone(),
                        expected,
                        actual: actual_sha.clone(),
                    });
                }
            }
            let modified_ns = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos().cast_signed());

            // Seal the verified bytes into the private snapshot root with the
            // locked mode: 0500 for executables (owner r-x), 0400 for
            // gate_spec scripts (owner r--, interpreted by `sh`).
            let sealed_mode = if def.kind == PluginKind::Executable {
                0o500u32
            } else {
                0o400
            };
            let snapshot_path = snapshot_dir.join(format!(
                "plugin-{}-{}",
                sanitize_snapshot_component(&def.name),
                &actual_sha[..16]
            ));
            fs::write(&snapshot_path, &bytes).map_err(|err| PluginError::SnapshotWrite {
                name: def.name.clone(),
                detail: format!("write sealed snapshot {}: {err}", snapshot_path.display()),
            })?;
            fs::set_permissions(&snapshot_path, fs::Permissions::from_mode(sealed_mode)).map_err(
                |err| PluginError::SnapshotWrite {
                    name: def.name.clone(),
                    detail: format!(
                        "chmod {sealed_mode:o} sealed snapshot {}: {err}",
                        snapshot_path.display()
                    ),
                },
            )?;

            Ok(LoadedPlugin {
                def: def.clone(),
                name: def.name.clone(),
                kind: def.kind,
                path: Some(snapshot_path),
                sha256: Some(actual_sha.clone()),
                snapshot: PluginSnapshot {
                    // Location keeps the canonical SOURCE path for change
                    // fingerprints; execution uses `path` (the snapshot).
                    location: canonical.display().to_string(),
                    sha256: Some(actual_sha),
                    len: bytes.len() as u64,
                    modified_ns,
                },
            })
        }
    }
}

/// Encode a digest byte slice as 64 lowercase hex characters.
fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Compute the lowercase hex SHA-256 of a byte slice.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex(&hasher.finalize())
}

/// Stream a file through SHA-256 and return the lowercase hex digest.
///
/// # Errors
///
/// Propagates filesystem read errors.
pub fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    // Heap-allocated 64 KiB streaming buffer (avoids a large stack array).
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(encode_hex(&hasher.finalize()))
}

/// Validate an `http_judge` endpoint: only `http`/`https` schemes, no
/// credentials in the authority, and no loopback/unspecified/link-local/
/// multicast or obfuscated-literal hosts (SSRF fail-closed). Private LAN
/// hosts (e.g. `http://10.0.0.5:9000/judge`) and ordinary public hostnames
/// are permitted.
///
/// The host classifier understands canonical IPv4/IPv6 literals plus the
/// classic inet_aton obfuscations (single-integer decimal/hex/octal,
/// octal-leading components, and shorthand `a.b`/`a.b.c` forms) and
/// IPv4-mapped/compatible IPv6 spellings.
///
/// # Errors
///
/// Returns a human-readable reason when the endpoint is unsafe.
pub fn validate_http_judge_endpoint(name: &str, endpoint: &str) -> Result<(), PluginError> {
    let reject = |reason: &str| PluginError::HttpEndpoint {
        name: name.to_string(),
        endpoint: endpoint.to_string(),
        reason: reason.to_string(),
    };

    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return Err(reject("missing `http://` or `https://` scheme"));
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(reject(&format!("scheme `{scheme}` is not http or https")));
    }
    // Authority ends at the first path/query/fragment delimiter.
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    if authority.is_empty() {
        return Err(reject("missing host"));
    }
    // Userinfo (`user:pass@host`) is forbidden: credentials in judge URLs
    // are an SSRF/credential-leak surface and the kernel never sends them.
    if authority.contains('@') {
        return Err(reject("userinfo credentials (`user@host`) are not allowed"));
    }

    // Split host and optional port (bracketed IPv6 is handled separately).
    let (host_raw, port_raw): (&str, Option<&str>) =
        if let Some(bracketed) = authority.strip_prefix('[').and_then(|s| s.split_once(']')) {
            let (inside, after) = bracketed;
            let port = after.strip_prefix(':').filter(|p| !p.is_empty());
            (inside, port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) if !port.contains(':') => (host, Some(port)),
                _ => (authority, None),
            }
        };
    if let Some(port) = port_raw
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().map_or(true, |p| p == 0))
    {
        return Err(reject(&format!("invalid port `{port}`")));
    }
    let host = host_raw.trim_end_matches('.');
    if host.is_empty() {
        return Err(reject("empty host"));
    }

    if host_is_forbidden(host) {
        return Err(reject(
            "loopback/unspecified/link-local/multicast or obfuscated local host is forbidden \
             for http_judge",
        ));
    }
    Ok(())
}

/// Classify a parsed host string (IPv6 bracket content, IPv4 literal in any
/// inet_aton form, or DNS name) against the SSRF denylist.
fn host_is_forbidden(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();

    // IPv6 literals (brackets already stripped).
    if host.contains(':') {
        if let Ok(addr) = host.parse::<std::net::Ipv6Addr>() {
            let oct = addr.octets();
            // ::1 loopback, :: unspecified, ff00::/8 multicast,
            // fe80::/10 link-local, fc00::/7 unique-local (ULA).
            let loopback = addr.is_loopback();
            let unspecified = addr.is_unspecified();
            let multicast = oct[0] == 0xff;
            let link_local = oct[0] == 0xfe && (oct[1] & 0xc0) == 0x80;
            let unique_local = (oct[0] & 0xfe) == 0xfc;
            if loopback || unspecified || multicast || link_local || unique_local {
                return true;
            }
            // IPv4-mapped (::ffff:a.b.c / ::ffff:7f00:1) and IPv4-compatible
            // (::127.0.0.1) spellings collapse to their embedded IPv4.
            if let Some(v4) = addr.to_ipv4_mapped().or_else(|| addr.to_ipv4()) {
                return ipv4_is_forbidden(v4);
            }
            return false;
        }
        // Unparseable IPv6-ish host: fail closed.
        return true;
    }

    // IPv4 literal in canonical or obfuscated form.
    if let Some(v4) = parse_obfuscated_ipv4(host) {
        return ipv4_is_forbidden(v4);
    }
    // An all-numeric/dotted-numeric host that is not a valid IP literal is
    // suspicious (e.g. `999.1.2.3`); fail closed rather than DNS-resolve.
    // Hex/octal obfuscations are already handled by `parse_obfuscated_ipv4`.
    if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') && host.contains('.') {
        return true;
    }

    // DNS names: localhost and its subdomains (case-insensitive).
    lower == "localhost" || lower.ends_with(".localhost")
}

/// Whether an IPv4 address falls in a forbidden range.
fn ipv4_is_forbidden(addr: std::net::Ipv4Addr) -> bool {
    let oct = addr.octets();
    // 127.0.0.0/8 loopback.
    oct[0] == 127
    // 0.0.0.0/8 unspecified / "this network".
    || oct[0] == 0
    // 169.254.0.0/16 link-local (cloud metadata 169.254.169.254).
    || (oct[0] == 169 && oct[1] == 254)
    // 224.0.0.0/4 multicast.
    || (oct[0] & 0b1111_0000) == 224
    // 255.255.255.255 limited broadcast (and any 255.255.255.x).
    || (oct[0] == 255 && oct[1] == 255 && oct[2] == 255)
}

/// Parse an IPv4 literal in the classic inet_aton forms:
///
/// * `a.b.c.d` — four parts, each decimal (`0177` is octal per inet_aton),
///   `0x..` hex, or leading-zero octal;
/// * `a.b.c` — `a`/`b` are 8-bit and `c` is 16-bit;
/// * `a.b` — `a` is 8-bit and `b` is 24-bit;
/// * `a` — one 32-bit integer in decimal/hex/octal (`2130706433`,
///   `0x7f000001`, `017700000001`).
///
/// Returns `None` when the string is not an IPv4 literal in any supported
/// form (ordinary hostnames return `None`).
#[allow(clippy::cast_possible_truncation)] // every cast is bounds-checked to its octet width
fn parse_obfuscated_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    if host.is_empty() || host.contains(':') {
        return None;
    }
    let parts: Vec<&str> = host.split('.').collect();
    let parse_part = |raw: &str, bits: u32| -> Option<u32> {
        if raw.is_empty() || raw.len() > 11 {
            return None;
        }
        let value = if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
            u32::from_str_radix(hex, 16).ok()?
        } else if raw.len() > 1 && raw.starts_with('0') && raw.bytes().all(|b| b.is_ascii_digit()) {
            // Leading-zero component is octal in inet_aton semantics.
            u32::from_str_radix(raw, 8).ok()?
        } else {
            raw.parse::<u32>().ok()?
        };
        let max = if bits >= 32 {
            u32::MAX
        } else {
            (1u32 << bits) - 1
        };
        (value <= max).then_some(value)
    };

    match parts.len() {
        1 => {
            let value = parse_part(parts[0], 32)?;
            Some(std::net::Ipv4Addr::from(value.to_be_bytes()))
        }
        2 => {
            let a = parse_part(parts[0], 8)?;
            let b = parse_part(parts[1], 24)?;
            Some(std::net::Ipv4Addr::new(
                a as u8,
                (b >> 16) as u8,
                (b >> 8) as u8,
                b as u8,
            ))
        }
        3 => {
            let a = parse_part(parts[0], 8)?;
            let b = parse_part(parts[1], 8)?;
            let c = parse_part(parts[2], 16)?;
            Some(std::net::Ipv4Addr::new(
                a as u8,
                b as u8,
                (c >> 8) as u8,
                c as u8,
            ))
        }
        4 => {
            let a = parse_part(parts[0], 8)?;
            let b = parse_part(parts[1], 8)?;
            let c = parse_part(parts[2], 8)?;
            let d = parse_part(parts[3], 8)?;
            Some(std::net::Ipv4Addr::new(a as u8, b as u8, c as u8, d as u8))
        }
        _ => None,
    }
}

/// One stage attempt execution request.
#[derive(Debug, Clone)]
pub struct StageExecRequest {
    /// Fully resolved argv; `argv[0]` is absolute for sandboxed execution.
    pub argv: Vec<String>,
    /// Per-stage working directory (created by the scheduler).
    pub work_dir: PathBuf,
    /// Explicit environment overrides (stage `env` plus attempt markers).
    pub env: BTreeMap<String, String>,
    /// Timeout in seconds (positive).
    pub timeout_s: u64,
    /// Required sandbox level.
    pub sandbox: SandboxLevel,
    /// Extra read-only bind sources required inside the sandbox (plugin/IR
    /// directories). All paths must be absolute and exist.
    pub ro_binds: Vec<PathBuf>,
}

/// Captured result of one stage attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageExecResult {
    /// Process exit code; `124`-style sentinel is not used for timeouts —
    /// [`Self::timed_out`] carries that signal and `exit_code` is `137`
    /// after the timeout kill.
    pub exit_code: i32,
    /// Bounded stdout (lossy UTF-8).
    pub stdout: String,
    /// Bounded stderr (lossy UTF-8).
    pub stderr: String,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Whether the timeout fired and the child was killed.
    pub timed_out: bool,
    /// Whether either stream exceeded the capture cap and was truncated.
    pub truncated: bool,
}

/// Executor setup/host faults (distinct from a non-zero stage exit).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StageExecError {
    /// Spawning the direct child failed.
    #[error("failed to spawn stage process: {0}")]
    Spawn(String),
    /// The sandbox profile could not be planned/compiled.
    #[error("sandbox plan failed: {0}")]
    SandboxPlan(String),
    /// The sandboxed launch could not be spawned.
    #[error("sandbox launch failed: {0}")]
    SandboxLaunch(String),
    /// The action kind cannot be executed by this runtime.
    #[error("{0}")]
    Unsupported(String),
}

/// Seam for executing stage attempts. Implementations must be `Send + Sync`
/// so the DAG scheduler can run parallel waves on scoped threads.
pub trait StageExecutor: Send + Sync {
    /// Execute one attempt and capture its bounded output.
    ///
    /// A non-zero exit is an [`Ok`] result with the exit code; only
    /// setup/host failures return [`Err`].
    fn execute(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError>;
}

/// Resolve a bare program name against `PATH` (and the fixed system
/// fallbacks) to an absolute path. Already-absolute names are returned
/// unchanged when they exist; otherwise the original name is returned so the
/// OS can produce the natural spawn error.
#[must_use]
pub fn resolve_program(program: &str, path_env: Option<&str>) -> String {
    let candidate = Path::new(program);
    if candidate.is_absolute() {
        return program.to_string();
    }
    let search = path_env.unwrap_or("");
    let mut dirs: Vec<&str> = search.split(':').filter(|d| !d.is_empty()).collect();
    for fallback in ["/usr/local/bin", "/usr/bin", "/bin"] {
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
    }
    for dir in dirs {
        let joined = Path::new(dir).join(program);
        if joined.is_file() {
            return joined.display().to_string();
        }
    }
    program.to_string()
}

/// Default subprocess executor: direct confined `Command` for
/// `sandbox: none`, `spawn-sandbox` bwrap profiles otherwise.
#[derive(Debug, Clone)]
pub struct SubprocessStageExecutor {
    /// bwrap program path (absolute preferred; `"bwrap"` uses PATH).
    pub bwrap_program: PathBuf,
    /// Per-stream capture cap in bytes.
    pub capture_limit_bytes: usize,
    /// Operator home used for sandbox path validation/shielding.
    pub host_home: PathBuf,
}

impl Default for SubprocessStageExecutor {
    fn default() -> Self {
        Self {
            bwrap_program: PathBuf::from("bwrap"),
            capture_limit_bytes: DEFAULT_CAPTURE_LIMIT_BYTES,
            host_home: PathBuf::from("/home/tiger"),
        }
    }
}

impl SubprocessStageExecutor {
    /// Construct with an explicit bwrap path and host home.
    #[must_use]
    pub fn new(bwrap_program: PathBuf, host_home: PathBuf) -> Self {
        Self {
            bwrap_program,
            capture_limit_bytes: DEFAULT_CAPTURE_LIMIT_BYTES,
            host_home,
        }
    }

    /// Run a child with piped bounded drains and a wall-clock timeout.
    ///
    /// On timeout the child's ENTIRE process group is killed with
    /// `/bin/kill -KILL -<pgid>` (the direct executor spawns with
    /// `process_group(0)`, so the child is a group leader and descendants
    /// that inherited the group — e.g. a backgrounded `sleep` grandchild —
    /// are reaped too), with `Child::kill` as fallback. Pipe-drain joins
    /// are bounded so a descendant that still holds a pipe fd can never
    /// block the wait past the drain grace; such a drain timeout marks the
    /// result `truncated`.
    fn capture_child(
        &self,
        mut child: Child,
        timeout: Duration,
    ) -> Result<StageExecResult, StageExecError> {
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let out_drain = spawn_capped_drain(
            stdout_pipe,
            Arc::clone(&stdout_buf),
            self.capture_limit_bytes,
        );
        let err_drain = spawn_capped_drain(
            stderr_pipe,
            Arc::clone(&stderr_buf),
            self.capture_limit_bytes,
        );

        let started = Instant::now();
        let mut timed_out = false;
        let exit_status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        timed_out = true;
                        kill_child_process_group(&mut child);
                        let status = child.wait().ok();
                        break status;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    kill_child_process_group(&mut child);
                    let _ = child.wait();
                    return Err(StageExecError::Spawn(format!("wait failed: {err}")));
                }
            }
        };

        // Bound the drain joins: reader threads end on pipe EOF, which the
        // process-group kill normally guarantees. If a pipe stays open
        // (unkilled external descendant), detach the readers after the grace
        // and flag truncation instead of blocking indefinitely.
        let drain_deadline = Instant::now() + DRAIN_JOIN_GRACE;
        let out_complete = join_drain_bounded(out_drain, drain_deadline);
        let err_complete = join_drain_bounded(err_drain, drain_deadline);
        let stdout_bytes = lock_buffer(&stdout_buf);
        let stderr_bytes = lock_buffer(&stderr_buf);
        let truncated = stdout_bytes.len() >= self.capture_limit_bytes
            || stderr_bytes.len() >= self.capture_limit_bytes
            || !out_complete
            || !err_complete;
        let exit_code = match exit_status {
            Some(status) => status.code().unwrap_or_else(|| {
                #[cfg(unix)]
                {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal().map_or(1, |sig| 128 + sig)
                }
                #[cfg(not(unix))]
                {
                    1
                }
            }),
            None => 137,
        };
        Ok(StageExecResult {
            exit_code: if timed_out { 137 } else { exit_code },
            stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            duration_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            timed_out,
            truncated,
        })
    }

    fn run_direct(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError> {
        let mut command = Command::new(&request.argv[0]);
        command.args(&request.argv[1..]);
        command.current_dir(&request.work_dir);
        // Inherit the operator environment (PATH/HOME needed by shebangs and
        // `env`), then apply the stage's explicit overrides and attempt
        // markers.
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        for (key, value) in &request.env {
            command.env(key, value);
        }
        // Put the child in its own process group (pgid == child pid) so a
        // timeout can kill the whole descendant tree with one
        // `kill -KILL -<pgid>`; the safe std API requires no `unsafe`.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command
            .spawn()
            .map_err(|err| StageExecError::Spawn(err.to_string()))?;
        self.capture_child(child, Duration::from_secs(request.timeout_s.max(1)))
    }

    fn run_sandboxed(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError> {
        // The scenario profile supplies the FHS read-only binds, runtime
        // shields, home shield, and the work-tree read/write bind. We use the
        // per-stage work directory as the profile tree and append the plugin
        // / IR directories as additional read-only binds afterwards.
        let mut profile = SandboxProfile::gate_scenario(
            &request.work_dir,
            &self.host_home,
            &[],
            None,
            None,
            request.argv.clone(),
        )
        .map_err(|err| StageExecError::SandboxPlan(err.to_string()))?;

        // Deterministic PATH inside the cleared sandbox so absolute shebang
        // scripts that call bare tools still resolve against the FHS binds.
        profile.env.vars.insert(
            "PATH".to_string(),
            std::ffi::OsString::from("/usr/local/bin:/usr/bin:/bin"),
        );
        for (key, value) in &request.env {
            profile
                .env
                .vars
                .insert(key.clone(), std::ffi::OsString::from(value.clone()));
        }
        for bind in &request.ro_binds {
            if bind.is_absolute() && bind.exists() {
                profile.mounts.push(MountSpec::RoBind {
                    src: bind.clone(),
                    dst: bind.clone(),
                });
            }
        }

        let backend = BwrapBackend {
            bwrap_program: self.bwrap_program.clone(),
            systemd_run_program: PathBuf::from("systemd-run"),
            systemd_scope: false,
            systemd_user_env: BTreeMap::new(),
        };
        let plan = backend
            .plan(&profile)
            .map_err(|err| StageExecError::SandboxPlan(err.to_string()))?;
        let mut prepared = plan
            .prepare_launch()
            .map_err(|err| StageExecError::SandboxPlan(err.to_string()))?;
        prepared
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = prepared
            .spawn()
            .map_err(|err| StageExecError::SandboxLaunch(err.to_string()))?;
        self.capture_child(child, Duration::from_secs(request.timeout_s.max(1)))
    }
}

impl StageExecutor for SubprocessStageExecutor {
    fn execute(&self, request: &StageExecRequest) -> Result<StageExecResult, StageExecError> {
        match request.sandbox {
            SandboxLevel::None => self.run_direct(request),
            SandboxLevel::Build | SandboxLevel::Strict => self.run_sandboxed(request),
        }
    }
}

/// Spawn a reader thread that drains a pipe into a capped shared buffer.
fn spawn_capped_drain<R: Read + Send + 'static>(
    pipe: Option<R>,
    buffer: Arc<Mutex<Vec<u8>>>,
    cap: usize,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut guard = buffer
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let remaining = cap.saturating_sub(guard.len());
                    if remaining > 0 {
                        let take = read.min(remaining);
                        guard.extend_from_slice(&chunk[..take]);
                    }
                    // Beyond the cap we keep reading (and discarding) so the
                    // child never blocks on a full pipe.
                }
            }
        }
    })
}

/// Lock a capture buffer tolerating a poisoned mutex.
fn lock_buffer(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Kill the entire process group of `child` (the direct executor spawns with
/// `process_group(0)`, so `child.id()` is the group id) using the safe
/// `/bin/kill -KILL -<pgid>` interface, then fall back to killing the direct
/// child handle. The caller reaps with `child.wait()`.
fn kill_child_process_group(child: &mut Child) {
    let pgid = child.id();
    // The direct executor spawns with `process_group(0)`, so `child.id()` is
    // the group id and this kills the whole descendant tree (including
    // backgrounded grandchildren that inherited the group).
    for kill_bin in ["/bin/kill", "/usr/bin/kill"] {
        if Path::new(kill_bin).is_file() {
            let _ = Command::new(kill_bin)
                .args(["-KILL", &format!("-{pgid}")])
                .status();
            break;
        }
    }
    // Always signal the direct child as a fallback (no `/bin/kill`, or the
    // group id does not exist for a sandbox child); `kill` on an already-dead
    // pid is ignored by the OS. The caller reaps with `child.wait()`.
    let _ = child.kill();
}

/// Join a pipe-drain reader with a bounded deadline. Returns `true` when the
/// reader finished (pipe EOF); `false` when it is still blocked after the
/// deadline (the handle is detached on drop and the stream is marked
/// truncated by the caller).
fn join_drain_bounded(handle: JoinHandle<()>, deadline: Instant) -> bool {
    loop {
        if handle.is_finished() {
            let _ = handle.join();
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_endpoint_ssrf_rules() {
        assert!(validate_http_judge_endpoint("j", "https://judge.example.com/hook").is_ok());
        assert!(validate_http_judge_endpoint("j", "http://10.0.0.5:9000/j").is_ok());
        assert!(validate_http_judge_endpoint("j", "http://192.168.1.10/j").is_ok());
        assert!(validate_http_judge_endpoint("j", "http://172.16.0.1/j").is_ok());
        assert!(validate_http_judge_endpoint("j", "http://[2606:4700::1]/j").is_ok());
        for bad in [
            "ftp://example.com/",
            "file:///etc/passwd",
            "HTTP://127.0.0.1:8080/j",
            "http://127.0.0.1:8080/j",
            "http://localhost:8080/j",
            "http://localhost./j",
            "http://foo.localhost/j",
            "http://[::1]/j",
            "http://[::]/j",
            "http://[fe80::1]/j",
            "http://[fc00::1]/j",
            "http://[ff02::1]/j",
            "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0:80/j",
            "http://224.0.0.1/j",
            // Obfuscated IPv4 literals.
            "http://2130706433/j",
            "http://0177.0.0.1/j",
            "http://0x7f000001/j",
            "http://127.1/j",
            "http://[::ffff:127.0.0.1]/j",
            "http://[::ffff:7f00:1]/j",
            "http://[::127.0.0.1]/j",
            // Credentials and invalid ports.
            "http://user:pass@127.0.0.1/j",
            "http://user@localhost/j",
            "http://example.com:0/j",
            "http://example.com:99999/j",
            "not-a-url",
        ] {
            assert!(
                validate_http_judge_endpoint("j", bad).is_err(),
                "expected SSRF rejection for {bad}"
            );
        }
    }

    #[test]
    fn obfuscated_ipv4_parser_forms() {
        let octets = |raw: &str| parse_obfuscated_ipv4(raw).map(|addr| addr.octets());
        assert_eq!(octets("2130706433"), Some([127, 0, 0, 1]));
        assert_eq!(octets("0x7f000001"), Some([127, 0, 0, 1]));
        assert_eq!(octets("0177.0.0.1"), Some([127, 0, 0, 1]));
        assert_eq!(octets("127.1"), Some([127, 0, 0, 1]));
        assert_eq!(octets("10.0.0.5"), Some([10, 0, 0, 5]));
        // Hostnames are not IPv4 literals.
        assert_eq!(parse_obfuscated_ipv4("judge.example.com"), None);
        // Out-of-range octet rejected.
        assert_eq!(parse_obfuscated_ipv4("999.1.2.3"), None);
    }

    #[test]
    fn plugin_load_seals_immutable_snapshot_with_locked_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "w4-plugin-snap-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let exec_src = dir.join("tool.sh");
        fs::write(&exec_src, b"#!/bin/sh\necho sealed-exec\n").unwrap();
        fs::set_permissions(&exec_src, fs::Permissions::from_mode(0o755)).unwrap();
        let spec_src = dir.join("gate.gate");
        fs::write(&spec_src, b"#!/bin/sh\necho sealed-spec\n").unwrap();
        fs::set_permissions(&spec_src, fs::Permissions::from_mode(0o644)).unwrap();

        let defs = vec![
            PluginDefIr {
                name: "tool".to_string(),
                kind: PluginKind::Executable,
                entrypoint: "tool.sh".to_string(),
                capabilities: vec![],
                sha256: None,
            },
            PluginDefIr {
                name: "gate".to_string(),
                kind: PluginKind::GateSpec,
                entrypoint: "gate.gate".to_string(),
                capabilities: vec![],
                sha256: None,
            },
        ];
        let registry = PluginRegistry::load_from_dir(&dir, &defs).expect("registry loads");
        let snap_root = registry.snapshot_dir().to_path_buf();
        assert!(snap_root.starts_with(std::env::temp_dir()));
        let root_mode = fs::metadata(&snap_root).unwrap().permissions().mode() & 0o777;
        assert_eq!(root_mode, 0o700);

        let tool = registry.get("tool").expect("tool loaded");
        let tool_snap = tool.path.clone().expect("exec has snapshot");
        assert!(tool_snap.starts_with(&snap_root));
        assert_ne!(tool_snap, exec_src);
        let tool_mode = fs::metadata(&tool_snap).unwrap().permissions().mode() & 0o777;
        assert_eq!(tool_mode, 0o500);
        assert_eq!(
            fs::read(&tool_snap).unwrap(),
            b"#!/bin/sh\necho sealed-exec\n"
        );

        let gate = registry.get("gate").expect("gate loaded");
        let gate_snap = gate.path.clone().expect("spec has snapshot");
        assert!(gate_snap.starts_with(&snap_root));
        let gate_mode = fs::metadata(&gate_snap).unwrap().permissions().mode() & 0o777;
        assert_eq!(gate_mode, 0o400);

        // Dropping the registry removes the private snapshot root only.
        drop(registry);
        assert!(!snap_root.exists(), "snapshot root cleaned on Drop");
        // The operator source directory and files are untouched.
        assert!(exec_src.exists());
        assert!(spec_src.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha_hex_known_vector() {
        // SHA-256 of empty string.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn resolve_program_absolute_and_path() {
        assert_eq!(resolve_program("/bin/sh", Some("/usr/bin")), "/bin/sh");
        let resolved = resolve_program("sh", Some(""));
        assert!(
            resolved.starts_with('/'),
            "expected absolute sh, got {resolved}"
        );
    }
}
