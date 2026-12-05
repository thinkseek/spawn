//! Native bubblewrap mount words and identity-pin verification for engine views.
//!
//! This is the host-local, serde-free port of the sandbox wire contract. Keep
//! every validation and diagnostic identical to the published `spawn-sandbox`
//! implementation: these checks are the launch boundary, not a convenience
//! serializer.

#[cfg(test)]
use std::collections::BTreeMap;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
use super::bwrap::Mask;

/// One filesystem mount or masking entry inside the engine view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WireMount {
    /// Read-only bind mount (`--ro-bind src dst`).
    RoBind {
        /// Host path.
        src: PathBuf,
        /// Container path.
        dst: PathBuf,
    },
    /// Best-effort read-only bind mount (`--ro-bind-try src dst`).
    RoBindTry {
        /// Host path.
        src: PathBuf,
        /// Container path.
        dst: PathBuf,
    },
    /// Read-write bind mount (`--bind src dst`).
    RwBind {
        /// Host path.
        src: PathBuf,
        /// Container path.
        dst: PathBuf,
    },
    /// Ensure a directory exists inside the sandbox (`--dir dst`).
    Dir {
        /// Container directory path.
        dst: PathBuf,
    },
    /// Remount an existing sandbox mount read-only (`--remount-ro dst`).
    RemountRo {
        /// Container mount path to remount read-only.
        dst: PathBuf,
    },
    /// Empty private tmpfs (`--tmpfs dst`).
    Tmpfs {
        /// Container path.
        dst: PathBuf,
        /// Optional size cap in bytes (`--size`).
        size_bytes: Option<u64>,
    },
    /// Mask a host secret file with a private 0444 empty file (`--ro-bind empty_file dst`).
    MaskFile {
        /// Empty host regular file (never `/dev/null`).
        empty_file: PathBuf,
        /// Host secret file path to shadow.
        dst: PathBuf,
    },
    /// Allowlisted host Unix-domain socket bind (`--ro-bind src dst`).
    ///
    /// Unlike a generic read-only bind, the source must be a real Unix socket
    /// whose full ancestor chain is trusted (real directories, no symlinks,
    /// sound ownership/mode); the planner records a [`PinnedMount`] identity
    /// pin and re-verifies it before launch.
    #[allow(dead_code)] // Required by the complete 11-variant wire grammar.
    UnixSocketBind {
        /// Host socket path (a real `S_IFSOCK` inode, identity-pinned).
        src: PathBuf,
        /// Target path inside the sandbox (typically the same absolute path).
        dst: PathBuf,
    },
    /// Private `/dev` (`--dev /dev`).
    Dev,
    /// Private `/proc` (`--proc /proc`).
    Proc,
    /// Symbolic link inside sandbox (`--symlink target link`).
    Symlink {
        /// Symlink target as raw path bytes (may be relative or non-UTF-8).
        target: PathBuf,
        /// Symlink destination inside sandbox.
        link: PathBuf,
    },
}

/// Errors returned while validating or planning engine-view mount words.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Preserve the complete published wire-error grammar.
pub(super) enum WireError {
    /// A mount or working directory path is invalid (relative, empty, or contains NUL).
    InvalidPath {
        /// Offending path string.
        path: String,
        /// Explanation.
        reason: String,
    },
    /// A forbidden credential or database URL environment variable would enter the sandbox.
    SecretEnvLeak {
        /// Offending variable name.
        key: String,
    },
    /// Sandbox profile lacked an explicit writable working tree or target root.
    MissingWritableRoot,
    /// Resource limits or cgroup v2 parameters failed validation.
    InvalidLimits(String),
    /// Requested isolation or backend feature is unsupported on this host.
    UnsupportedOnHost(String),
    /// Backend-specific validation error.
    BackendValidation(String),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPath { path, reason } => {
                write!(formatter, "invalid sandbox path `{path}`: {reason}")
            }
            Self::SecretEnvLeak { key } => write!(
                formatter,
                "forbidden environment variable `{key}` blocked from entering sandbox"
            ),
            Self::MissingWritableRoot => formatter
                .write_str("sandbox profile requires at least one writable workspace/tmp mount"),
            Self::InvalidLimits(reason) => write!(formatter, "invalid resource limits: {reason}"),
            Self::UnsupportedOnHost(reason) => {
                write!(formatter, "sandbox backend unsupported on host: {reason}")
            }
            Self::BackendValidation(reason) => {
                write!(formatter, "sandbox backend validation error: {reason}")
            }
        }
    }
}

impl std::error::Error for WireError {}

/// Kind of a host path whose inode identity is pinned into a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PinnedMountKind {
    /// A private empty `0o444` regular file bound over a secret file.
    MaskFile,
    /// A trusted host Unix-domain socket bound read-only into the sandbox.
    UnixSocket,
}

/// A mount source validated at plan time and pinned by its kernel identity
/// (`st_dev`, `st_ino`, `st_uid`, `st_mode`).
///
/// Verification re-stats every pinned source and re-runs the trusted-ancestor
/// chain and file-type checks before launch, so an inode swap between planning
/// and launch is detected and fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PinnedMount {
    /// Whether the pinned source is a mask file or a Unix socket.
    pub(super) kind: PinnedMountKind,
    /// Host source path as validated and normalized at plan time.
    pub(super) src: PathBuf,
    /// Destination path inside the sandbox.
    pub(super) dst: PathBuf,
    /// `st_dev` of the source inode.
    pub(super) dev: u64,
    /// `st_ino` of the source inode.
    pub(super) ino: u64,
    /// `st_uid` of the source inode.
    pub(super) uid: u32,
    /// `st_mode` of the source inode (full mode bits).
    pub(super) mode: u32,
    /// Exact 0-based index of the `--ro-bind` token of this pin's path-bind
    /// triple inside the emitted argv.
    pub(super) argv_index: Option<usize>,
}

/// Validate and serialize `mounts` into native bubblewrap CLI arguments
/// ([`OsString`], so non-UTF-8 paths are preserved byte-for-byte).
///
/// Every path is lexically normalized through [`normalize_abs_path`] so
/// equivalent spellings (`//`, `/./`, `/foo//bar`) cannot bypass root checks.
/// Writable binds onto the normalized root `/` are refused. Mask-file and
/// Unix-socket sources produce identity pins in mount order.
#[allow(clippy::too_many_lines)] // mount-kind stream with identity pins and colliding slots
pub(super) fn emit_mount_args_os(
    mounts: &[WireMount],
    args: &mut Vec<OsString>,
) -> Result<Vec<PinnedMount>, WireError> {
    let mut pins = Vec::new();
    for mount in mounts {
        match mount {
            WireMount::RoBind { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            WireMount::RoBindTry { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind-try"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            WireMount::RwBind { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                if d.as_os_str() == "/" {
                    return Err(WireError::InvalidPath {
                        path: "/".to_string(),
                        reason: "refusing writable mount of `/` root (normalized destination)"
                            .to_string(),
                    });
                }
                args.push(OsString::from("--bind"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            WireMount::Dir { dst } => {
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--dir"));
                args.push(d.into_os_string());
            }
            WireMount::RemountRo { dst } => {
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--remount-ro"));
                args.push(d.into_os_string());
            }
            WireMount::Tmpfs { dst, size_bytes } => {
                let d = normalize_abs_path(dst)?;
                if let Some(sz) = size_bytes {
                    args.push(OsString::from("--size"));
                    args.push(OsString::from(sz.to_string()));
                }
                args.push(OsString::from("--tmpfs"));
                args.push(d.into_os_string());
            }
            WireMount::MaskFile { empty_file, dst } => {
                let (empty, metadata) = validate_mask_file_checked(empty_file)?;
                let d = normalize_abs_path(dst)?;
                // Record the exact index of this triple's `--ro-bind` token in
                // the emitted vector so launch can splice THIS slot even when
                // an earlier generic bind shares the same `(src, dst)` pair
                // (Codex R6 P1-1).
                let slot = args.len();
                args.push(OsString::from("--ro-bind"));
                args.push(empty.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::MaskFile,
                    &empty,
                    &d,
                    &metadata,
                    Some(slot),
                ));
            }
            WireMount::UnixSocketBind { src, dst } => {
                let (s, metadata) = validate_unix_socket_source(src)?;
                let d = normalize_abs_path(dst)?;
                let slot = args.len();
                args.push(OsString::from("--ro-bind"));
                args.push(s.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::UnixSocket,
                    &s,
                    &d,
                    &metadata,
                    Some(slot),
                ));
            }
            WireMount::Dev => {
                args.push(OsString::from("--dev"));
                args.push(OsString::from("/dev"));
            }
            WireMount::Proc => {
                args.push(OsString::from("--proc"));
                args.push(OsString::from("/proc"));
            }
            WireMount::Symlink { target, link } => {
                let target_bytes = target.as_os_str().as_encoded_bytes();
                if target_bytes.is_empty() || target_bytes.contains(&0) {
                    return Err(WireError::InvalidPath {
                        path: target.to_string_lossy().into_owned(),
                        reason: "symlink target is empty or contains a NUL byte".to_string(),
                    });
                }
                let l = normalize_abs_path(link)?;
                args.push(OsString::from("--symlink"));
                // Push the raw target OsString: relative targets and
                // non-UTF-8 byte sequences must reach bwrap unchanged.
                args.push(target.as_os_str().to_owned());
                args.push(l.into_os_string());
            }
        }
    }
    Ok(pins)
}

/// Build an identity pin from source metadata (Unix `dev`/`ino`/`uid`/`mode`).
///
/// `argv_index` is the exact index of the pin's `--ro-bind` token in the
/// argument vector passed to [`emit_mount_args_os`].
pub(super) fn pin_from_metadata(
    kind: PinnedMountKind,
    src: &Path,
    dst: &Path,
    metadata: &std::fs::Metadata,
    argv_index: Option<usize>,
) -> PinnedMount {
    #[cfg(unix)]
    {
        PinnedMount {
            kind,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            uid: metadata.uid(),
            mode: metadata.mode(),
            argv_index,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        PinnedMount {
            kind,
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            dev: 0,
            ino: 0,
            uid: 0,
            mode: 0,
            argv_index,
        }
    }
}

/// Strictly validate a MaskFile source and return its normalized path plus
/// metadata for identity pinning.
///
/// The file must be an absolute normalized path, a real zero-byte non-symlink
/// regular file with permission bits exactly `0o444`, and have a trusted
/// ancestor chain. `/dev/null`, FIFOs, devices, writable files, and symlinks
/// are rejected without being followed.
pub(super) fn validate_mask_file_checked(
    empty_file: &Path,
) -> Result<(PathBuf, std::fs::Metadata), WireError> {
    let normalized = normalize_abs_path(empty_file)?;
    let rendered = normalized.to_string_lossy().into_owned();
    if normalized == Path::new("/") || normalized == Path::new("/dev/null") {
        return Err(WireError::InvalidPath {
            path: rendered,
            reason: "MaskFile must use a real 0444 empty regular file, never /dev/null".to_string(),
        });
    }
    let metadata =
        std::fs::symlink_metadata(&normalized).map_err(|error| WireError::InvalidPath {
            path: rendered.clone(),
            reason: format!("mask empty file cannot be stat'd with symlink_metadata: {error}"),
        })?;
    if !metadata.file_type().is_file() {
        return Err(WireError::InvalidPath {
            path: rendered,
            reason: "mask empty file must be a regular non-symlink file (symlinks, directories, \
                     FIFOs, and devices are rejected)"
                .to_string(),
        });
    }
    if metadata.len() != 0 {
        return Err(WireError::InvalidPath {
            path: rendered,
            reason: "mask empty file must be zero bytes".to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode();
        // R5 P2-3: test the full permission mask so setuid/setgid/sticky
        // bits (e.g. mode 0o4444) are rejected instead of being truncated to
        // the low nine bits and mistaken for 0o444.
        if mode & 0o7777 != 0o444 {
            return Err(WireError::InvalidPath {
                path: rendered,
                reason: format!(
                    "mask empty file must have permission bits exactly 0o444, got {:04o}; \
                     modes such as 0o400/0o555/0o4444 or any writable/setuid bit are rejected",
                    mode & 0o7777
                ),
            });
        }
    }
    validate_trusted_ancestor_chain(&normalized, &metadata)?;
    Ok((normalized, metadata))
}

/// Lexically normalize an absolute sandbox path without touching the filesystem.
///
/// The normalization rejects empty/NUL-containing paths, relative paths, and
/// any `..` component. Redundant separators, `.` components, and trailing
/// slashes collapse so equivalent spellings cannot bypass root checks.
pub(super) fn normalize_abs_path(path: &Path) -> Result<PathBuf, WireError> {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return Err(WireError::InvalidPath {
            path: String::new(),
            reason: "path is empty".to_string(),
        });
    }
    if raw.contains(&0) {
        return Err(WireError::InvalidPath {
            path: path.to_string_lossy().into_owned(),
            reason: "path contains a NUL byte".to_string(),
        });
    }
    if !path.is_absolute() {
        return Err(WireError::InvalidPath {
            path: path.to_string_lossy().into_owned(),
            reason: "sandbox path must be absolute".to_string(),
        });
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => normalized.push(Path::new("/")),
            std::path::Component::CurDir => {
                // Collapse `.` components.
            }
            std::path::Component::ParentDir => {
                return Err(WireError::InvalidPath {
                    path: path.to_string_lossy().into_owned(),
                    reason: "sandbox path must not contain '..' components".to_string(),
                });
            }
            std::path::Component::Normal(part) => normalized.push(Path::new(part)),
            std::path::Component::Prefix(_) => {
                // Unix targets have no prefixes; on non-Unix the absolute
                // check above already accepted a Windows prefix, which this
                // crate does not support for sandbox paths.
                return Err(WireError::InvalidPath {
                    path: path.to_string_lossy().into_owned(),
                    reason: "unsupported path prefix".to_string(),
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(Path::new("/"));
    }
    Ok(normalized)
}

/// Build a [`WireError::InvalidPath`] with a rendered (lossy) path; error
/// strings are the one place a String API is required.
pub(super) fn invalid_path(path: &Path, reason: impl std::fmt::Display) -> WireError {
    WireError::InvalidPath {
        path: path.to_string_lossy().into_owned(),
        reason: reason.to_string(),
    }
}

/// Canonicalize the longest existing prefix of `path` and re-append the
/// non-existent tail components lexically.
fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&existing) {
            Ok(canonical) => {
                let mut resolved = canonical;
                for part in tail.into_iter().rev() {
                    resolved.push(part);
                }
                return Some(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = existing.file_name()?;
                tail.push(name.to_owned());
                existing = existing.parent()?.to_path_buf();
            }
            Err(_) => return None,
        }
    }
}

/// Whole runtime directories that may carry pathname Unix sockets. A socket
/// source must name the socket FILE inside one of these, never the directory.
const RUNTIME_SOCKET_ROOTS: &[&str] = &["/run", "/var/run", "/tmp", "/var/tmp"];

/// Strict validation for a host Unix socket explicitly bind-mounted into an
/// engine view. The source must be a real socket, not a runtime directory or
/// filesystem root, and must pass the trusted ancestor chain.
fn validate_unix_socket_source(path: &Path) -> Result<(PathBuf, std::fs::Metadata), WireError> {
    let normalized = normalize_abs_path(path)?;
    for root in RUNTIME_SOCKET_ROOTS {
        let root_path = normalize_abs_path(Path::new(root))?;
        if normalized == root_path {
            return Err(invalid_path(
                &normalized,
                format!(
                    "UnixSocketBind source must name the socket file, not the whole runtime directory `{root}`"
                ),
            ));
        }
    }
    if let Some(resolved) = canonicalize_lenient(&normalized) {
        if resolved.as_os_str() == "/" {
            return Err(invalid_path(
                &normalized,
                "UnixSocketBind source must not resolve to the filesystem root `/`",
            ));
        }
        for root in RUNTIME_SOCKET_ROOTS {
            let root_canonical =
                std::fs::canonicalize(Path::new(root)).unwrap_or_else(|_| PathBuf::from(root));
            if resolved == root_canonical {
                return Err(invalid_path(
                    &normalized,
                    format!(
                        "UnixSocketBind source resolves to the whole runtime directory `{root}`"
                    ),
                ));
            }
        }
    }
    let metadata = std::fs::symlink_metadata(&normalized).map_err(|error| {
        invalid_path(
            &normalized,
            format!(
                "UnixSocketBind source cannot be stat'd with symlink_metadata; the socket must \
                 exist at plan time: {error}"
            ),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !metadata.file_type().is_socket() {
            return Err(invalid_path(
                &normalized,
                "UnixSocketBind source must be a real Unix domain socket (symlinks, regular \
                 files, directories and FIFOs are rejected)"
                    .to_string(),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        return Err(WireError::UnsupportedOnHost(
            "Unix socket validation is only supported on Unix hosts".to_string(),
        ));
    }
    validate_trusted_ancestor_chain(&normalized, &metadata)?;
    Ok((normalized, metadata))
}

/// Kernel overflow uid reported for uids unmapped inside a user namespace.
///
/// An unprivileged bubblewrap enters a user namespace whose uid map covers
/// only the invoking user (the gate shape measured on the gate host: a
/// narrow single-uid map such as `501 501 1`); host inodes owned by
/// unmapped uids — notably host root on the read-only root bind — then stat
/// as the kernel overflow uid, normally `65534` (the value of
/// `/proc/sys/kernel/overflowuid`). The value is read from the kernel
/// interface so the check tracks the host rather than a hard-coded guess;
/// the fallback is the kernel's compiled-in default. This is a system fact
/// read at validation time, never a test-only environment seam (ADR-013).
#[cfg(unix)]
fn kernel_overflow_uid() -> u32 {
    std::fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(65534)
}

/// Parse the mapped inside-uid ranges of a `/proc/self/uid_map` text.
///
/// Each non-empty line has the form `inside outside length` and describes a
/// range of `length` namespace-local (inside) uids starting at `inside`.
/// Returns the inside ranges as `(start, end_exclusive)`. Malformed lines,
/// zero lengths and overflowing ends are skipped; an empty result means the
/// map could not be interpreted and every caller must fail closed.
#[cfg(unix)]
fn parse_uid_map_inside_ranges(map_text: &str) -> Vec<(u32, u32)> {
    let mut ranges = Vec::new();
    for line in map_text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(inside), Some(_outside), Some(length)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Ok(inside), Ok(length)) = (inside.parse::<u32>(), length.parse::<u32>()) else {
            continue;
        };
        if length == 0 {
            continue;
        }
        let Some(end) = inside.checked_add(length) else {
            continue;
        };
        ranges.push((inside, end));
    }
    ranges
}

/// Whether `uid` belongs to any mapped inside-uid range.
#[cfg(unix)]
fn uid_is_mapped_in_ranges(uid: u32, ranges: &[(u32, u32)]) -> bool {
    ranges.iter().any(|&(start, end)| start <= uid && uid < end)
}

/// Pure decision for the overflow-uid trust gate.
///
/// The kernel reports inode owners that have no mapping in the current user
/// namespace as the overflow uid (normally `65534`). That is the correct
/// shape inside the gate's unprivileged bwrap, whose map is a narrow
/// single-uid map (measured: `1000 1000 1` on N252 and `501 501 1` on the
/// gate host): neither inside uid `0` nor the overflow uid is mapped, so
/// host-root-owned directories on the read-only root bind (`/`, `/var`, ...)
/// stat as the overflow uid while the runner's own scratch chain stats with
/// the source owner uid. On a normal host the map is the full identity range
/// (`0 0 4294967295`), in which `0` and `65534` are both real mapped uids
/// (`root` and `nobody`); an owner stat of the overflow uid must then carry
/// no namespace trust.
///
/// The gate therefore opens only when the map is non-empty and NEITHER
/// inside uid `0` NOR `overflow_uid` lies in any mapped inside range.
#[cfg(unix)]
fn overflow_trust_allowed_by_uid_map(map_text: &str, overflow_uid: u32) -> bool {
    let ranges = parse_uid_map_inside_ranges(map_text);
    !ranges.is_empty()
        && !uid_is_mapped_in_ranges(0, &ranges)
        && !uid_is_mapped_in_ranges(overflow_uid, &ranges)
}

/// Read the process uid map and decide whether the overflow uid is an
/// unmapped namespace artifact rather than a real mapped account.
///
/// A missing/unreadable/unparseable map returns `false` (fail closed): the
/// overflow exemption is never granted on uncertainty.
#[cfg(unix)]
fn overflow_uid_is_unmapped(overflow_uid: u32) -> bool {
    std::fs::read_to_string("/proc/self/uid_map")
        .is_ok_and(|text| overflow_trust_allowed_by_uid_map(&text, overflow_uid))
}

/// Structural path scope in which an overflow-owned tier may be the
/// unmapped bind-mounted host root chain.
///
/// The overflow owner clause is not a generic "trust nobody-owned
/// directories" rule. It applies only to tiers that remain part of the
/// read-only host root bind in the gate layout:
/// - the filesystem root `/` itself;
/// - direct top-level children of `/` (`/var`, `/home`, `/opt`, `/srv`,
///   `/usr`, ...) — matched structurally by `parent() == Some("/")`, so the
///   gate needs no directory name list;
/// - a small bounded set of conventional shared temp/run roots one level
///   deeper (`/var/tmp`, `/var/run`, and the macOS `/private/var`,
///   `/private/tmp` parity paths), which some sandbox shapes leave on the
///   root bind instead of overmounting.
///
/// Deeper paths (`/tmp/nobody-dir`, `/var/tmp/nobody-dir`,
/// `/home/<user>/x`) are never part of that root chain in the gate topology:
/// those tiers are gate-private tmpfs/binds owned by the run uid, and an
/// overflow uid there is an unmapped/attacker-owned inode that must fail
/// closed.
#[cfg(unix)]
fn overflow_root_chain_scope(path: &Path) -> bool {
    if path.as_os_str() == "/" {
        return true;
    }
    if path
        .parent()
        .is_some_and(|parent| parent.as_os_str() == "/")
    {
        return true;
    }
    matches!(
        path.to_str(),
        Some("/var/tmp" | "/var/run" | "/private/var" | "/private/tmp")
    )
}

/// Whether an ancestor directory's owner is a trusted principal for a pinned
/// mount source.
///
/// Trusted owners are:
/// - uid `0` (root) on a normal host;
/// - the pinned source's own owner (`leaf_uid`), i.e. the gate/test user
///   that created the scratch chain;
/// - the kernel overflow uid, but ONLY when (a) the process uid map proves
///   the overflow uid is unmapped in this user namespace
///   ([`overflow_uid_is_unmapped`]) and (b) the tier is inside the
///   structural root-chain scope ([`overflow_root_chain_scope`]). On a normal
///   host 65534 is the real `nobody` and the map gate keeps the clause
///   closed; a real nobody-owned directory at any deeper path is refused in
///   every shape.
#[cfg(unix)]
fn ancestor_owner_is_trusted(
    path: &Path,
    uid: u32,
    leaf_uid: u32,
    overflow_uid: u32,
    overflow_unmapped: bool,
) -> bool {
    uid == 0
        || uid == leaf_uid
        || (overflow_unmapped && uid == overflow_uid && overflow_root_chain_scope(path))
}

/// Whether a group/other-writable HIGHER ancestor is safe against entry
/// swaps.
///
/// The ancestor checks exist because an actor who can write a directory in
/// the chain could rename or replace the pinned mount source and make the
/// sandbox bind an attacker-controlled inode. The exact mitigation for a
/// group/other-writable directory is the sticky bit (`S_ISVTX`, `0o1000`,
/// the `/tmp`/`/var/tmp` pattern): in a sticky directory only the entry
/// owner, the directory owner, or `CAP_FOWNER` may rename or unlink an
/// entry, so a third party cannot swap a chain component it does not own.
/// A group/other-writable directory WITHOUT the sticky bit (`0o0777`,
/// `0o0775`, `0o0770`, ...) lets any writer swap entries and is refused at
/// every higher tier. A mode with no group/other-write bits is trivially
/// safe.
#[cfg(unix)]
fn writable_ancestor_is_sticky_safe(mode: u32) -> bool {
    (mode & 0o022) == 0 || (mode & 0o1000) != 0
}

/// Owner check for one walked ancestor tier; on refusal the diagnostic
/// states which overflow-uid gate is in effect on this host.
#[cfg(unix)]
fn ensure_ancestor_owner_trusted(
    current: &Path,
    uid: u32,
    leaf_uid: u32,
    overflow_uid: u32,
    overflow_unmapped: bool,
) -> Result<(), WireError> {
    if ancestor_owner_is_trusted(current, uid, leaf_uid, overflow_uid, overflow_unmapped) {
        return Ok(());
    }
    let overflow_clause = if overflow_unmapped {
        format!(
            "; the kernel overflow uid ({overflow_uid}) is accepted only for an unmapped \
             host-root-chain tier (the uid map proves it unmapped and the path is `/`, a \
             direct child of `/`, or a conventional /var/tmp-style root)"
        )
    } else {
        format!(
            "; the kernel overflow uid ({overflow_uid}) is a mapped uid on this host (the \
             uid map covers it) or the tier is outside the host-root chain scope, so it is \
             never trusted as a namespace artifact"
        )
    };
    Err(invalid_path(
        current,
        format!(
            "ancestor directory must be owned by root or the pinned source owner \
             (directory uid={uid}, source uid={leaf_uid}){overflow_clause}"
        ),
    ))
}

/// Validate the full trusted ancestor chain of a pinned mount source.
///
/// Every ancestor must be a real directory whose canonical path equals its
/// lexical path (no symlink component). Ownership and mode rules are
/// tier aware:
///
/// * The **immediate parent** of the pinned source is the directory that
///   contains the source entry itself. It must be owned by root or the source
///   owner and must not be group/other-writable at all: the pinned source
///   path is predictable inside that directory, so a writer could pre-create
///   the leaf as their own entry (then `leaf_uid` is the attacker and the
///   owner clause cannot distinguish it), and the sticky bit does not protect
///   an entry its own owner created.
/// * Every **higher ancestor** must be owned by root or the source owner, but
///   a group/other-writable directory is accepted when it carries the sticky
///   bit (`S_ISVTX`, `0o1000` — the `/tmp`/`/var/tmp` pattern): in a sticky
///   directory only the entry owner, the directory owner, or `CAP_FOWNER`
///   may rename or unlink an entry, so a third party cannot swap the chain
///   component leading to the source. A group/other-writable ancestor
///   without the sticky bit (`0o0777`, `0o0775`, `0o0770`, ...) lets any
///   writer swap entries and is refused.
///
/// Inside an unprivileged user namespace (the gate's rootless bwrap shape),
/// host-root-owned ancestors on the read-only root bind stat as the kernel
/// overflow uid; the narrow [`ancestor_owner_is_trusted`] clause handles that
/// without trusting arbitrary unexpected uids.
pub(super) fn validate_trusted_ancestor_chain(
    leaf: &Path,
    leaf_meta: &std::fs::Metadata,
) -> Result<(), WireError> {
    #[cfg(unix)]
    {
        let leaf_uid = leaf_meta.uid();
        let overflow_uid = kernel_overflow_uid();
        let overflow_unmapped = overflow_uid_is_unmapped(overflow_uid);
        let mut current = leaf
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let mut immediate = true;
        loop {
            let metadata = std::fs::symlink_metadata(&current).map_err(|error| {
                invalid_path(
                    &current,
                    format!("trusted ancestor chain cannot stat directory: {error}"),
                )
            })?;
            if !metadata.file_type().is_dir() {
                return Err(invalid_path(
                    &current,
                    "ancestor in the trusted chain is not a real directory (a symlink component?)",
                ));
            }
            let canonical = std::fs::canonicalize(&current).map_err(|error| {
                invalid_path(
                    &current,
                    format!("trusted ancestor chain cannot canonicalize directory: {error}"),
                )
            })?;
            if canonical != current {
                return Err(invalid_path(
                    &current,
                    format!(
                        "ancestor path contains a symlink component: lexical `{}` but canonical `{}`",
                        current.display(),
                        canonical.display()
                    ),
                ));
            }
            ensure_ancestor_owner_trusted(
                &current,
                metadata.uid(),
                leaf_uid,
                overflow_uid,
                overflow_unmapped,
            )?;
            let mode = metadata.mode() & 0o7777;
            if immediate {
                if mode & 0o022 != 0 {
                    return Err(invalid_path(
                        &current,
                        format!(
                            "immediate parent of the pinned source is group/other-writable \
                             (mode {mode:04o}); the immediate container must not be writable by \
                             group or other because the pinned source path is predictable and \
                             the sticky bit does not protect an entry its own owner created; an \
                             attacker could create or swap the mount source"
                        ),
                    ));
                }
            } else if !writable_ancestor_is_sticky_safe(mode) {
                return Err(invalid_path(
                    &current,
                    format!(
                        "ancestor directory is group/other-writable (mode {mode:04o}) without \
                         the sticky bit (S_ISVTX); a third party could rename or replace the \
                         chain component and swap the pinned mount source. A group/other-writable \
                         sticky directory (the /tmp or /var/tmp pattern) is accepted because \
                         sticky semantics let only the entry owner, the directory owner, or root \
                         swap an entry"
                    ),
                ));
            }
            immediate = false;
            if current.as_os_str() == "/" {
                break;
            }
            let Some(parent) = current.parent() else {
                break;
            };
            current = parent.to_path_buf();
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (leaf, leaf_meta);
        Err(WireError::UnsupportedOnHost(
            "trusted ancestor chain validation is only supported on Unix hosts".to_string(),
        ))
    }
}

/// Re-validate every [`PinnedMount`] in `pins` immediately before launch.
pub(super) fn verify_pinned_mounts_list(pins: &[PinnedMount]) -> Result<(), WireError> {
    for pin in pins {
        let metadata =
            std::fs::symlink_metadata(&pin.src).map_err(|error| WireError::InvalidPath {
                path: pin.src.to_string_lossy().into_owned(),
                reason: format!("pinned mount source cannot be stat'd: {error}"),
            })?;
        validate_trusted_ancestor_chain(&pin.src, &metadata)?;
        #[cfg(unix)]
        {
            if metadata.dev() != pin.dev
                || metadata.ino() != pin.ino
                || metadata.uid() != pin.uid
                || metadata.mode() != pin.mode
            {
                return Err(WireError::BackendValidation(format!(
                    "pinned {} source `{}` identity changed since planning \
                     (planned dev={} ino={} uid={} mode={:04o}; now \
                     dev={} ino={} uid={} mode={:04o}); refusing to launch \
                     the swapped mount source",
                    match pin.kind {
                        PinnedMountKind::MaskFile => "mask file",
                        PinnedMountKind::UnixSocket => "Unix socket",
                    },
                    pin.src.display(),
                    pin.dev,
                    pin.ino,
                    pin.uid,
                    pin.mode & 0o7777,
                    metadata.dev(),
                    metadata.ino(),
                    metadata.uid(),
                    metadata.mode() & 0o7777,
                )));
            }
        }
        match pin.kind {
            PinnedMountKind::MaskFile => {
                // R5 P2-3: compare the full permission mask (setuid/setgid/
                // sticky bits included) so a `0o4444` mask is rejected rather
                // than truncated to `0o444`.
                if !metadata.file_type().is_file()
                    || metadata.len() != 0
                    || metadata.mode() & 0o7777 != 0o444
                {
                    return Err(WireError::InvalidPath {
                        path: pin.src.to_string_lossy().into_owned(),
                        reason: "pinned MaskFile source is no longer an empty 0o444 regular file"
                            .to_string(),
                    });
                }
            }
            PinnedMountKind::UnixSocket => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::FileTypeExt;
                    if !metadata.file_type().is_socket() {
                        return Err(WireError::InvalidPath {
                            path: pin.src.to_string_lossy().into_owned(),
                            reason: "pinned UnixSocket source is no longer a Unix domain socket"
                                .to_string(),
                        });
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = metadata;
                    return Err(WireError::UnsupportedOnHost(
                        "Unix socket pin verification is only supported on Unix hosts".to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The mount, environment, unset-variable, and working-directory pieces
/// recovered from a native bwrap argument stream.
#[cfg(test)]
type ParsedBwrapArgs = (
    Vec<WireMount>,
    BTreeMap<String, OsString>,
    Vec<String>,
    Option<PathBuf>,
);

/// Walk native `BwrapView` OsString words (program skipped, `--` stops the
/// walk) and recover the wire mount and environment pieces. Every mount flag
/// is parsed as its own [`WireMount`] variant so best-effort `--ro-bind-try`,
/// `--dir`, and `--remount-ro` are not collapsed into strict binds.
///
/// Path arguments and `--setenv` values stay raw [`OsString`] bytes. Only
/// environment keys require strict UTF-8 (variable names are ASCII by
/// contract).
#[cfg(test)]
pub(super) fn parse_bwrap_os_args(
    words: &[OsString],
    masks: &[Mask],
    fallback_workdir: &Path,
) -> Result<ParsedBwrapArgs, String> {
    let mut mounts = Vec::new();
    let mut vars = BTreeMap::new();
    let mut unset_vars = Vec::new();
    // The native words normally carry `--chdir <workspace_dest>`; the
    // fallback keeps the launch workspace when no `--chdir` is present
    // (e.g. a probe-shaped word stream). `Option` lets a chdir-less probe
    // round-trip as `None` and emit no `--chdir` on re-plan.
    let mut workdir: Option<PathBuf> = Some(fallback_workdir.to_path_buf());
    let strict_utf8 = |raw: OsString| -> Result<String, String> {
        raw.into_string()
            .map_err(|bytes| format!("non-UTF-8 bwrap argument: {}", bytes.to_string_lossy()))
    };
    let mut idx = 1usize; // skip program binary
    while idx < words.len() {
        // Every bwrap flag is ASCII; only the argument words may carry raw
        // non-UTF-8 bytes, and those are handled as OsString/PathBuf below.
        let Some(flag) = words[idx].to_str() else {
            idx += 1;
            continue;
        };
        match flag {
            "--" => break,
            "--ro-bind" if idx + 2 < words.len() => {
                let src = PathBuf::from(words[idx + 1].clone());
                let dst = PathBuf::from(words[idx + 2].clone());
                if masks.contains(&Mask::File(dst.clone())) {
                    mounts.push(WireMount::MaskFile {
                        empty_file: src,
                        dst,
                    });
                } else {
                    mounts.push(WireMount::RoBind { src, dst });
                }
                idx += 3;
            }
            // `--ro-bind-try` is a distinct mount variant: collapsing it to
            // `RoBind` would make the re-planned argv demand a source that
            // the native plan treated as best-effort.
            "--ro-bind-try" if idx + 2 < words.len() => {
                mounts.push(WireMount::RoBindTry {
                    src: PathBuf::from(words[idx + 1].clone()),
                    dst: PathBuf::from(words[idx + 2].clone()),
                });
                idx += 3;
            }
            "--bind" if idx + 2 < words.len() => {
                mounts.push(WireMount::RwBind {
                    src: PathBuf::from(words[idx + 1].clone()),
                    dst: PathBuf::from(words[idx + 2].clone()),
                });
                idx += 3;
            }
            "--tmpfs" if idx + 1 < words.len() => {
                mounts.push(WireMount::Tmpfs {
                    dst: PathBuf::from(words[idx + 1].clone()),
                    size_bytes: None,
                });
                idx += 2;
            }
            "--dev" if idx + 1 < words.len() => {
                mounts.push(WireMount::Dev);
                idx += 2;
            }
            "--proc" if idx + 1 < words.len() => {
                mounts.push(WireMount::Proc);
                idx += 2;
            }
            "--symlink" if idx + 2 < words.len() => {
                mounts.push(WireMount::Symlink {
                    target: PathBuf::from(words[idx + 1].clone()),
                    link: PathBuf::from(words[idx + 2].clone()),
                });
                idx += 3;
            }
            "--dir" if idx + 1 < words.len() => {
                mounts.push(WireMount::Dir {
                    dst: PathBuf::from(words[idx + 1].clone()),
                });
                idx += 2;
            }
            "--remount-ro" if idx + 1 < words.len() => {
                mounts.push(WireMount::RemountRo {
                    dst: PathBuf::from(words[idx + 1].clone()),
                });
                idx += 2;
            }
            "--setenv" if idx + 2 < words.len() => {
                // Keys are environment variable names (ASCII by contract) and
                // stay strict UTF-8; values are arbitrary OsString bytes and
                // must survive unchanged (Codex R4 P2-3).
                let key = strict_utf8(words[idx + 1].clone())?;
                let value = words[idx + 2].clone();
                vars.insert(key, value);
                idx += 3;
            }
            "--unsetenv" if idx + 1 < words.len() => {
                unset_vars.push(strict_utf8(words[idx + 1].clone())?);
                idx += 2;
            }
            "--chdir" if idx + 1 < words.len() => {
                workdir = Some(PathBuf::from(words[idx + 1].clone()));
                idx += 2;
            }
            _ => idx += 1,
        }
    }
    Ok((mounts, vars, unset_vars, workdir))
}

#[cfg(test)]
mod wire_tests {
    use super::*;

    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[cfg(unix)]
    fn empty_mask(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, []).expect("create empty mask");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
            .expect("chmod mask to 0444");
        path
    }

    /// A private 0700 scratch directory under a short, canonical root
    /// (`/tmp` when it exists, else `std::env::temp_dir()`), so the Unix
    /// domain socket paths created below stay well under `SUN_LEN` (108)
    /// even with a ~92-byte `TMPDIR`.
    ///
    /// The directory is created atomically and exclusively with
    /// `DirBuilder::create` (never `create_dir_all` over a predictable
    /// name in the shared `/tmp`: an existing entry, symlink included,
    /// makes us retry with a fresh sequence instead of reusing it) and the
    /// returned guard removes it on drop, before any listener outlives it.
    #[cfg(unix)]
    struct ShortScratch(PathBuf);

    #[cfg(unix)]
    impl ShortScratch {
        fn create(prefix: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let root = if Path::new("/tmp").is_dir() {
                std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
            } else {
                std::env::temp_dir()
            };
            for _ in 0..32 {
                let seq = NEXT.fetch_add(1, Ordering::Relaxed);
                let dir = root.join(format!("{prefix}-{}-{seq}", std::process::id()));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Self(dir),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => {
                        panic!("create the short scratch {}: {error}", dir.display())
                    }
                }
            }
            panic!(
                "could not allocate a unique short scratch under {}",
                root.display()
            )
        }
    }

    #[cfg(unix)]
    impl std::ops::Deref for ShortScratch {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    #[cfg(unix)]
    impl Drop for ShortScratch {
        fn drop(&mut self) {
            let _ = crate::scratch::remove_tree(&self.0);
        }
    }

    #[test]
    fn normalize_abs_path_collapses_spellings_and_rejects_escape() {
        assert_eq!(normalize_abs_path(Path::new("//")).unwrap(), Path::new("/"));
        assert_eq!(
            normalize_abs_path(Path::new("/home/u/./.rustup")).unwrap(),
            Path::new("/home/u/.rustup")
        );
        assert_eq!(
            normalize_abs_path(Path::new("/home/u//.rustup/")).unwrap(),
            Path::new("/home/u/.rustup")
        );
        for path in ["/home/u/../etc", "relative/path", ""] {
            assert!(
                matches!(
                    normalize_abs_path(Path::new(path)),
                    Err(WireError::InvalidPath { .. })
                ),
                "invalid path must be rejected: {path:?}"
            );
        }
    }

    #[test]
    fn emit_mount_args_serializes_mirror_mount_variants() {
        let mounts = vec![
            WireMount::Dir {
                dst: PathBuf::from("/data"),
            },
            WireMount::Tmpfs {
                dst: PathBuf::from("/"),
                size_bytes: Some(4096),
            },
            WireMount::RoBindTry {
                src: PathBuf::from("/usr"),
                dst: PathBuf::from("/usr"),
            },
            WireMount::Symlink {
                target: PathBuf::from("usr/bin"),
                link: PathBuf::from("/bin"),
            },
            WireMount::RemountRo {
                dst: PathBuf::from("/"),
            },
            WireMount::Dev,
            WireMount::Proc,
            WireMount::RoBind {
                src: PathBuf::from("/"),
                dst: PathBuf::from("//"),
            },
            WireMount::RwBind {
                src: PathBuf::from("/tmp/work"),
                dst: PathBuf::from("/work"),
            },
        ];
        let mut args = Vec::new();
        let pins = emit_mount_args_os(&mounts, &mut args).expect("emit mirror mounts");
        assert!(pins.is_empty());
        let expected: Vec<OsString> = [
            "--dir",
            "/data",
            "--size",
            "4096",
            "--tmpfs",
            "/",
            "--ro-bind-try",
            "/usr",
            "/usr",
            "--symlink",
            "usr/bin",
            "/bin",
            "--remount-ro",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--ro-bind",
            "/",
            "/",
            "--bind",
            "/tmp/work",
            "/work",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(args, expected);
    }

    #[test]
    fn writable_root_is_refused_after_normalization() {
        for dst in ["//", "/.", "/./", "/./."] {
            let mut args = Vec::new();
            let err = emit_mount_args_os(
                &[WireMount::RwBind {
                    src: PathBuf::from("/tmp/work"),
                    dst: PathBuf::from(dst),
                }],
                &mut args,
            )
            .expect_err("writable root spelling must be refused");
            assert_eq!(
                err.to_string(),
                "invalid sandbox path `/`: refusing writable mount of `/` root \
                 (normalized destination)"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn mask_file_validation_enforces_real_empty_exact_0444_file() {
        // macOS exposes TMPDIR through /var -> /private/var. Construct every
        // source below the canonical tempdir so the strict ancestor validator
        // sees lexical and canonical paths that are identical by construction.
        let tempdir = std::fs::canonicalize(std::env::temp_dir()).expect("canonicalize tempdir");
        let scratch = crate::Scratch::new_in(&tempdir, "spawn-host-wire-mask-validation");
        let sound = empty_mask(&scratch, "sound");
        validate_mask_file_checked(&sound).expect("sound mask validates");

        for mode in [0o400, 0o555, 0o644, 0o666, 0o4444] {
            let file = scratch.join(format!("mask-{mode:o}"));
            std::fs::write(&file, []).expect("create mode fixture");
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode))
                .expect("chmod mode fixture");
            let err = validate_mask_file_checked(&file).expect_err("wrong mode must fail");
            assert!(err.to_string().contains("exactly 0o444"), "{err}");
        }

        let nonempty = scratch.join("nonempty");
        std::fs::write(&nonempty, b"not empty").expect("write nonempty fixture");
        assert!(validate_mask_file_checked(&nonempty).is_err());

        let link = scratch.join("mask-link");
        std::os::unix::fs::symlink(&sound, &link).expect("mask symlink");
        assert!(validate_mask_file_checked(&link).is_err());
        assert!(validate_mask_file_checked(Path::new("/dev/null")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn emit_pins_mask_and_socket_with_exact_identity_and_slots() {
        // A short canonical /tmp root keeps `relay.sock` under SUN_LEN even
        // when TMPDIR itself is ~92 bytes long.
        let scratch = ShortScratch::create("sh-w-emit");
        let mask = empty_mask(&scratch, "empty");
        let socket = scratch.join("relay.sock");
        assert!(
            socket.as_os_str().len() < 100,
            "socket path must stay under SUN_LEN: {}",
            socket.display()
        );
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind socket");
        let mask_dst = PathBuf::from("/home/u/.secret");
        let socket_dst = PathBuf::from("/run/relay.sock");
        let mounts = vec![
            WireMount::MaskFile {
                empty_file: mask.clone(),
                dst: mask_dst.clone(),
            },
            WireMount::UnixSocketBind {
                src: socket.clone(),
                dst: socket_dst.clone(),
            },
        ];
        let mut args = vec![OsString::from("bwrap")];
        let pins = emit_mount_args_os(&mounts, &mut args).expect("emit pinned mounts");
        assert_eq!(pins.len(), 2);
        assert_eq!(pins[0].kind, PinnedMountKind::MaskFile);
        assert_eq!(pins[0].argv_index, Some(1));
        assert_eq!(pins[0].src, mask);
        assert_eq!(pins[0].dst, mask_dst);
        assert_eq!(pins[1].kind, PinnedMountKind::UnixSocket);
        assert_eq!(pins[1].argv_index, Some(4));
        assert_eq!(pins[1].src, socket);
        assert_eq!(pins[1].dst, socket_dst);

        for (pin, kind) in [
            (&pins[0], PinnedMountKind::MaskFile),
            (&pins[1], PinnedMountKind::UnixSocket),
        ] {
            let meta = std::fs::symlink_metadata(&pin.src).expect("source metadata");
            assert_eq!(pin.kind, kind);
            assert_eq!(pin.dev, meta.dev());
            assert_eq!(pin.ino, meta.ino());
            assert_eq!(pin.uid, meta.uid());
            assert_eq!(pin.mode, meta.mode());
        }
        verify_pinned_mounts_list(&pins).expect("fresh pins verify");

        std::fs::remove_file(&pins[0].src).expect("unlink mask");
        std::fs::write(&pins[0].src, b"replacement").expect("replace mask");
        let err = verify_pinned_mounts_list(&pins).expect_err("swapped mask must fail");
        assert!(
            err.to_string().contains("identity changed since planning"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pin_verification_uses_full_mode_and_exact_tamper_diagnostics() {
        let tempdir = std::fs::canonicalize(std::env::temp_dir()).expect("canonicalize tempdir");
        let scratch = crate::Scratch::new_in(&tempdir, "spawn-host-wire-pin-tamper");
        let mask = empty_mask(&scratch, "empty");
        let meta = std::fs::symlink_metadata(&mask).expect("mask metadata");
        let full = pin_from_metadata(
            PinnedMountKind::MaskFile,
            &mask,
            Path::new("/mask"),
            &meta,
            None,
        );
        verify_pinned_mounts_list(std::slice::from_ref(&full)).expect("full mode pin verifies");

        let truncated = PinnedMount {
            mode: meta.mode() & 0o777,
            ..full.clone()
        };
        let err = verify_pinned_mounts_list(&[truncated]).expect_err("truncated mode must fail");
        assert!(
            err.to_string().contains("identity changed since planning"),
            "{err}"
        );

        std::fs::set_permissions(&mask, std::fs::Permissions::from_mode(0o644))
            .expect("make mask writable for tamper fixture");
        std::fs::write(&mask, b"tampered").expect("tamper mask contents");
        let changed_meta = std::fs::symlink_metadata(&mask).expect("changed metadata");
        let changed = pin_from_metadata(
            PinnedMountKind::MaskFile,
            &mask,
            Path::new("/mask"),
            &changed_meta,
            None,
        );
        let err = verify_pinned_mounts_list(&[changed]).expect_err("bad mask contract must fail");
        assert_eq!(
            err.to_string(),
            format!(
                "invalid sandbox path `{}`: pinned MaskFile source is no longer an empty 0o444 regular file",
                mask.display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn socket_pin_rejects_replacement_regular_file() {
        // Short canonical /tmp root: the bound path stays under SUN_LEN with
        // a long TMPDIR and the exclusive 0700 scratch is RAII-removed.
        let scratch = ShortScratch::create("sh-w-tamper");
        let socket = scratch.join("relay.sock");
        assert!(
            socket.as_os_str().len() < 100,
            "socket path must stay under SUN_LEN: {}",
            socket.display()
        );
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind socket");
        let meta = std::fs::symlink_metadata(&socket).expect("socket metadata");
        let pin = pin_from_metadata(
            PinnedMountKind::UnixSocket,
            &socket,
            Path::new("/relay.sock"),
            &meta,
            None,
        );
        drop(listener);
        std::fs::remove_file(&socket).expect("unlink socket");
        std::fs::write(&socket, b"not a socket").expect("replace socket");
        let replacement_meta = std::fs::symlink_metadata(&socket).expect("replacement metadata");
        let replacement = PinnedMount {
            dev: replacement_meta.dev(),
            ino: replacement_meta.ino(),
            uid: replacement_meta.uid(),
            mode: replacement_meta.mode(),
            ..pin
        };
        let err = verify_pinned_mounts_list(&[replacement]).expect_err("regular file must fail");
        assert!(
            err.to_string()
                .contains("pinned UnixSocket source is no longer a Unix domain socket"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn parse_preserves_mount_variants_raw_paths_and_environment_bytes() {
        use std::os::unix::ffi::OsStringExt;

        let raw_value = OsString::from_vec(b"/tmp/raw-\xff".to_vec());
        let raw_target = OsString::from_vec(b"target-\xfe".to_vec());
        let words = vec![
            OsString::from("bwrap"),
            OsString::from("--ro-bind-try"),
            OsString::from("/usr"),
            OsString::from("/usr"),
            OsString::from("--dir"),
            OsString::from("/data"),
            OsString::from("--remount-ro"),
            OsString::from("/"),
            OsString::from("--symlink"),
            raw_target.clone(),
            OsString::from("/raw-link"),
            OsString::from("--setenv"),
            OsString::from("TMPDIR"),
            raw_value.clone(),
            OsString::from("--unsetenv"),
            OsString::from("HOME"),
            OsString::from("--chdir"),
            OsString::from("/work"),
            OsString::from("--"),
        ];
        let (mounts, vars, unset, workdir) =
            parse_bwrap_os_args(&words, &[], Path::new("/fallback")).expect("parse words");
        assert!(matches!(mounts[0], WireMount::RoBindTry { .. }));
        assert!(matches!(mounts[1], WireMount::Dir { .. }));
        assert!(matches!(mounts[2], WireMount::RemountRo { .. }));
        assert_eq!(
            mounts[3],
            WireMount::Symlink {
                target: PathBuf::from(raw_target),
                link: PathBuf::from("/raw-link"),
            }
        );
        assert_eq!(vars["TMPDIR"], raw_value);
        assert_eq!(unset, ["HOME"]);
        assert_eq!(workdir, Some(PathBuf::from("/work")));

        let bad_key = vec![
            OsString::from("bwrap"),
            OsString::from("--setenv"),
            OsString::from_vec(b"BAD-\xff-KEY".to_vec()),
            OsString::from("value"),
        ];
        assert!(parse_bwrap_os_args(&bad_key, &[], Path::new("/unused")).is_err());
    }

    #[cfg(unix)]
    fn chmod_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .unwrap_or_else(|error| panic!("chmod {mode:04o} {}: {error}", path.display()));
    }

    /// Create a leaf file inside `parent` and return its path plus metadata.
    #[cfg(unix)]
    fn make_leaf(parent: &Path, name: &str) -> (PathBuf, std::fs::Metadata) {
        let leaf = parent.join(name);
        std::fs::write(&leaf, []).expect("create leaf");
        let meta = std::fs::symlink_metadata(&leaf).expect("leaf metadata");
        (leaf, meta)
    }

    /// The exemption for world-writable ancestors is narrow: a
    /// group/other-writable HIGHER ancestor that lacks the sticky bit must
    /// still be refused, with the real rule and the offending path in the
    /// diagnostic. Every chain directory below the bad tier is pinned to an
    /// explicit mode so the result is independent of the process umask.
    #[cfg(unix)]
    #[test]
    fn non_sticky_world_writable_higher_ancestor_is_refused() {
        let scratch = crate::Scratch::new("wire-nonsticky-higher");
        let base = std::fs::canonicalize(scratch.path()).expect("canonical scratch");
        chmod_mode(&base, 0o700);

        let bad = base.join("bad-shared");
        std::fs::create_dir(&bad).expect("bad ancestor");
        chmod_mode(&bad, 0o777); // world-writable, NO sticky bit

        let chain = bad.join("chain");
        std::fs::create_dir(&chain).expect("chain below bad ancestor");
        chmod_mode(&chain, 0o755); // immediate parent of the leaf: strict-safe

        let (leaf, meta) = make_leaf(&chain, "source.mask");
        let err = validate_trusted_ancestor_chain(&leaf, &meta)
            .expect_err("a world-writable non-sticky higher ancestor must be refused");
        let text = err.to_string();
        assert!(
            text.contains("sticky bit (S_ISVTX)"),
            "diagnostic must state the sticky rule: {text}"
        );
        assert!(
            text.contains("mode 0777"),
            "diagnostic must name the mode: {text}"
        );
        assert!(
            text.contains(&bad.to_string_lossy().to_string()),
            "diagnostic must name the refused ancestor `{}`: {text}",
            bad.display()
        );
    }

    /// The IMMEDIATE parent keeps the strict rule with no sticky exception:
    /// a world-writable immediate container is refused even though the sticky
    /// bit would protect entries owned by others (the leaf path is
    /// predictable and its owner is the test runner itself).
    #[cfg(unix)]
    #[test]
    fn world_writable_non_sticky_immediate_parent_is_refused() {
        let scratch = crate::Scratch::new("wire-nonsticky-immediate");
        let base = std::fs::canonicalize(scratch.path()).expect("canonical scratch");
        chmod_mode(&base, 0o700);

        let immediate = base.join("immediate");
        std::fs::create_dir(&immediate).expect("immediate parent");
        chmod_mode(&immediate, 0o777);

        let (leaf, meta) = make_leaf(&immediate, "source");
        let err = validate_trusted_ancestor_chain(&leaf, &meta)
            .expect_err("a world-writable immediate parent must be refused");
        let text = err.to_string();
        assert!(
            text.contains("immediate parent of the pinned source"),
            "diagnostic must identify the immediate tier: {text}"
        );
        assert!(
            text.contains("mode 0777"),
            "diagnostic must name the mode: {text}"
        );
        assert!(
            text.contains(&immediate.to_string_lossy().to_string()),
            "diagnostic must name the refused immediate parent: {text}"
        );
    }

    /// A group/other-writable HIGHER ancestor carrying the sticky bit is
    /// accepted — the `/tmp`/`/var/tmp` pattern — including when it is owned
    /// by the source owner rather than root (the fleet shared-TMPDIR shape
    /// `/var/tmp/spawn` mode 1777 owned by the gate user). The rule is the
    /// sticky bit, not root ownership.
    #[cfg(unix)]
    #[test]
    fn sticky_world_writable_higher_ancestor_is_accepted_for_any_owner() {
        assert!(writable_ancestor_is_sticky_safe(0o1777));
        assert!(writable_ancestor_is_sticky_safe(0o1775));
        assert!(writable_ancestor_is_sticky_safe(0o1770));
        assert!(!writable_ancestor_is_sticky_safe(0o777));
        assert!(!writable_ancestor_is_sticky_safe(0o775));
        assert!(!writable_ancestor_is_sticky_safe(0o770));
        assert!(writable_ancestor_is_sticky_safe(0o755));

        let scratch = crate::Scratch::new("wire-sticky-accept");
        let base = std::fs::canonicalize(scratch.path()).expect("canonical scratch");
        chmod_mode(&base, 0o700);

        let sticky = base.join("sticky-tmp");
        std::fs::create_dir(&sticky).expect("sticky ancestor");
        chmod_mode(&sticky, 0o1777);
        assert_eq!(
            std::fs::symlink_metadata(&sticky)
                .expect("sticky meta")
                .mode()
                & 0o1000,
            0o1000,
            "fixture must actually carry S_ISVTX"
        );

        let chain = sticky.join("chain");
        std::fs::create_dir(&chain).expect("chain");
        chmod_mode(&chain, 0o755);
        let (leaf, meta) = make_leaf(&chain, "source.mask");
        validate_trusted_ancestor_chain(&leaf, &meta)
            .expect("a sticky world-writable higher ancestor must be accepted");
    }

    /// The overflow-uid trust gate is deliberately narrow: it opens only for
    /// a non-empty uid map in which inside uid `0` and the overflow uid are
    /// both unmapped (the gate's rootless-bwrap single-uid shape); a normal
    /// full identity map (where 65534 is the real `nobody`) and malformed
    /// maps fail closed.
    #[cfg(unix)]
    #[test]
    fn overflow_uid_trust_gate_is_narrow_and_fails_closed() {
        const OV: u32 = 65534;
        // Measured gate shape on the gate host / N252 Codex-vendored bwrap:
        // the runner uid is identity-mapped alone; host root and nobody are
        // both unmapped.
        assert!(overflow_trust_allowed_by_uid_map(
            "      501       501          1\n",
            OV
        ));
        assert!(overflow_trust_allowed_by_uid_map(
            "      1000       1000          1\n",
            OV
        ));
        // Shape measured by the upstream fix on N252: inside 1000 maps to
        // outside root; inside 0 and the overflow uid stay unmapped.
        assert!(overflow_trust_allowed_by_uid_map(
            "      1000          0          1\n",
            OV
        ));
        // Normal host: full identity range — root and nobody are real mapped
        // accounts, so the namespace clause must stay closed.
        assert!(!overflow_trust_allowed_by_uid_map(
            "         0          0 4294967295\n",
            OV
        ));
        // A map that explicitly covers the overflow uid (a real nobody).
        assert!(!overflow_trust_allowed_by_uid_map(
            "         0          0      65534\n        65534      65534          1\n",
            OV
        ));
        // A classic bwrap map that maps the runner to inside root: inside 0
        // IS mapped, so the clause does not apply (that shape reports the
        // runner's own files as uid 0 and is handled by the root/owner
        // clauses instead).
        assert!(!overflow_trust_allowed_by_uid_map(
            "         0       1000          1\n",
            OV
        ));
        // Missing/empty/malformed maps fail closed.
        assert!(!overflow_trust_allowed_by_uid_map("", OV));
        assert!(!overflow_trust_allowed_by_uid_map("not a uid map\n", OV));
        assert!(!overflow_trust_allowed_by_uid_map(
            "         0          0          0\n",
            OV
        ));
    }

    /// The overflow owner clause is scoped to the structural host-root chain;
    /// deeper temp directories are never granted it.
    #[cfg(unix)]
    #[test]
    fn overflow_root_chain_scope_is_structural() {
        const OV: u32 = 65534;
        assert!(overflow_root_chain_scope(Path::new("/")));
        assert!(overflow_root_chain_scope(Path::new("/var")));
        assert!(overflow_root_chain_scope(Path::new("/home")));
        assert!(overflow_root_chain_scope(Path::new("/tmp")));
        assert!(overflow_root_chain_scope(Path::new("/var/tmp")));
        assert!(overflow_root_chain_scope(Path::new("/var/run")));
        assert!(overflow_root_chain_scope(Path::new("/private/tmp")));
        assert!(overflow_root_chain_scope(Path::new("/private/var")));
        assert!(!overflow_root_chain_scope(Path::new("/tmp/nobody-dir")));
        assert!(!overflow_root_chain_scope(Path::new("/var/tmp/nobody-dir")));
        assert!(!overflow_root_chain_scope(Path::new("/home/tiger/scratch")));
        assert!(!overflow_root_chain_scope(Path::new("/data01/tmp/x")));

        // Root and source owner always trusted.
        assert!(ancestor_owner_is_trusted(Path::new("/"), 0, 501, OV, false));
        assert!(ancestor_owner_is_trusted(
            Path::new("/tmp/x"),
            501,
            501,
            OV,
            false
        ));
        // Overflow uid without a proven-unmapped map is never trusted.
        assert!(!ancestor_owner_is_trusted(
            Path::new("/"),
            OV,
            501,
            OV,
            false
        ));
        // Proven unmapped AND in root-chain scope -> trusted (the gate shape).
        assert!(ancestor_owner_is_trusted(Path::new("/"), OV, 501, OV, true));
        assert!(ancestor_owner_is_trusted(
            Path::new("/var"),
            OV,
            501,
            OV,
            true
        ));
        // Proven unmapped but a deeper path -> still refused.
        assert!(!ancestor_owner_is_trusted(
            Path::new("/tmp/x"),
            OV,
            501,
            OV,
            true
        ));
        // Any other unexpected uid is never accepted.
        assert!(!ancestor_owner_is_trusted(
            Path::new("/"),
            12345,
            501,
            OV,
            true
        ));
        assert!(!ancestor_owner_is_trusted(
            Path::new("/tmp/x"),
            12345,
            501,
            OV,
            false
        ));
    }
}
