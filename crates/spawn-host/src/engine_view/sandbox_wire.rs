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
/// only the invoking user; host inodes owned by unmapped uids (notably host
/// root on the read-only root bind) then stat as the kernel overflow uid,
/// normally `65534` (the value of `/proc/sys/kernel/overflowuid`). The value
/// is read from the kernel interface so the check tracks the host rather than
/// a hard-coded guess; the fallback is the kernel's compiled-in default. This
/// is a system fact read at validation time, never a test-only environment
/// seam (ADR-013).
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
/// single-uid map (measured on N252: `1000 0 1`): neither inside uid `0`
/// nor the overflow uid is mapped, so host-root-owned directories on the
/// read-only root bind (`/`, `/var`, ...) stat as the overflow uid. On a
/// normal host the map is the full identity range (`0 0 4294967295`), in
/// which `0` and `65534` are both real mapped uids (`root` and `nobody`);
/// an owner stat of the overflow uid must then carry no namespace trust.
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
/// overflow exemption is never granted on uncertainty. This is a system fact
/// read at validation time, never a test-only environment seam (ADR-013).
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
///   `/mnt`, `/usr`, ...) — matched structurally by `parent() == Some("/")`,
///   so the gate needs no directory name list;
/// - a small bounded set of conventional shared temp/run roots one level
///   deeper (`/var/tmp`, `/var/run`, and the macOS `/private/var`,
///   `/private/tmp` parity paths), which some sandbox shapes leave on the
///   root bind instead of overmounting.
///
/// Deeper paths (`/tmp/nobody-dir`, `/var/tmp/nobody-dir`,
/// `/home/<user>/x`) are never part of that root chain in the gate topology:
/// those tiers are gate-private tmpfs/binds owned by the run uid, and an
/// overflow uid there is an unmapped/attacker-owned inode that must fail
/// closed. Attacker-planted directories additionally appear as mapped
/// uids, which the owner check rejects unless they equal the source owner.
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
///   structural root-chain scope ([`overflow_root_chain_scope`]). This is
///   the gate's unprivileged-bwrap shape where the bind-mounted host root
///   and its top-level dirs (`/`, `/var`, ...) are owned by an unmapped host
///   root and stat as the overflow uid. On a normal host 65534 is the real
///   `nobody` and the map gate keeps the clause closed; a real
///   nobody-owned directory at any deeper path is refused in every shape.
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

/// Which tier of the ancestor walk a directory occupies.
///
/// The mode rule is tier-dependent (see [`ancestor_tier_mode_allows`]): the
/// leaf's immediate parent is the directory that contains the pinned source
/// entry itself and gets the strict rule; every higher ancestor gets the
/// sticky-aware rule.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AncestorTier {
    /// The first directory walked: `leaf.parent()`, the direct container of
    /// the pinned source entry.
    Immediate,
    /// Any ancestor above the immediate parent.
    Higher,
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
/// entry, so a third party cannot swap a source it does not own. A
/// group/other-writable directory WITHOUT the sticky bit (`0o0777`,
/// `0o0775`, `0o0770`, `0o0722`, ...) lets any writer swap entries and is
/// refused at every higher tier.
#[cfg(unix)]
fn writable_ancestor_is_sticky_safe(mode: u32) -> bool {
    (mode & 0o022) == 0 || (mode & 0o1000) != 0
}

/// Whether the permission mode of an ancestor tier is safe against entry
/// swaps.
///
/// At the IMMEDIATE parent there is no sticky exception at all. The pinned
/// source is a predictable path inside this directory; a pre-creation
/// attacker who can write the immediate parent can create that leaf first
/// as their own entry (then `leaf_uid` is the attacker and the owner clause
/// cannot distinguish it). The sticky bit does not protect an entry its own
/// owner created — sticky only blocks a THIRD party from swapping it. No
/// legitimate pinned-source chain needs a group/other-writable immediate
/// parent: `BwrapView::private_dir` is mode `0700` and every test scratch
/// root is created `0700` (or `0755` under a `022` umask). Higher tiers use
/// the sticky-aware [`writable_ancestor_is_sticky_safe`] rule.
#[cfg(unix)]
fn ancestor_tier_mode_allows(tier: AncestorTier, mode: u32) -> bool {
    match tier {
        AncestorTier::Immediate => (mode & 0o022) == 0,
        AncestorTier::Higher => writable_ancestor_is_sticky_safe(mode),
    }
}

/// Owner check for one walked ancestor tier; on refusal the diagnostic
/// states which overflow-uid gate is in effect on this host.
#[cfg(unix)]
fn ensure_ancestor_owner_trusted(
    current: &Path,
    metadata: &std::fs::Metadata,
    leaf_uid: u32,
    overflow_uid: u32,
    overflow_unmapped: bool,
) -> Result<(), WireError> {
    use std::os::unix::fs::MetadataExt;
    let uid = metadata.uid();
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
             uid map covers it), so it is never trusted as a namespace artifact"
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

/// Mode check for one walked ancestor tier, with the tier-specific rule and
/// diagnostic (strict immediate parent vs sticky-aware higher tiers).
#[cfg(unix)]
fn ensure_ancestor_mode_safe(
    current: &Path,
    tier: AncestorTier,
    mode: u32,
) -> Result<(), WireError> {
    if ancestor_tier_mode_allows(tier, mode) {
        return Ok(());
    }
    let reason = match tier {
        AncestorTier::Immediate => format!(
            "the immediate parent of the pinned source is group/other-writable (mode {:04o}); \
             the immediate parent must have no group/other write bits and the sticky bit is \
             no exception here: a writer can pre-create the predictable source leaf as their \
             own entry, and sticky does not protect an entry its own owner created. Refuse \
             the pinned mount source",
            mode & 0o7777
        ),
        AncestorTier::Higher => format!(
            "higher ancestor directory is group/other-writable (mode {:04o}) without the \
             sticky bit (0o1000); in a non-sticky writable directory any user can rename or \
             replace the pinned mount source, so the chain is refused (sticky world-writable \
             roots such as /tmp and /var/tmp are accepted at higher tiers)",
            mode & 0o7777
        ),
    };
    Err(invalid_path(current, reason))
}

/// Validate the full trusted ancestor chain of a pinned mount source.
///
/// Every ancestor must be a real directory whose canonical path equals its
/// lexical path (no symlink component). At every tier the directory must be
/// owned by root or the pinned source owner, with the user-namespace
/// overflow-uid exception gated on the parsed uid map and limited to the
/// structural host-root chain (see [`ancestor_owner_is_trusted`] and
/// [`overflow_root_chain_scope`]). The mode rule is tier-dependent (see
/// [`ancestor_tier_mode_allows`]): the leaf's immediate parent must have no
/// group/other write bits at all (no sticky exception, against pre-created
/// predictable leaves), while higher ancestors accept group/other write bits
/// only when the sticky bit is set.
///
/// These rules are the launch boundary against a swapped mount source:
/// symlink components are rejected outright; a writable immediate parent is
/// refused even when sticky; non-sticky writable higher ancestors are
/// refused; and sticky world-writable temp roots (`/tmp`, `/var/tmp`, or a
/// gate-private sticky scratch root) at HIGHER tiers are accepted because
/// sticky semantics block third-party entry replacement.
pub(super) fn validate_trusted_ancestor_chain(
    leaf: &Path,
    leaf_meta: &std::fs::Metadata,
) -> Result<(), WireError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let leaf_uid = leaf_meta.uid();
        let overflow_uid = kernel_overflow_uid();
        let overflow_unmapped = overflow_uid_is_unmapped(overflow_uid);
        let mut current = leaf
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        // The first walked directory is the leaf's immediate parent; every
        // later directory is a higher ancestor.
        let mut tier = AncestorTier::Immediate;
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
                &metadata,
                leaf_uid,
                overflow_uid,
                overflow_unmapped,
            )?;
            ensure_ancestor_mode_safe(&current, tier, metadata.mode())?;
            if current.as_os_str() == "/" {
                break;
            }
            let Some(parent) = current.parent() else {
                break;
            };
            current = parent.to_path_buf();
            tier = AncestorTier::Higher;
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

    /// A [`crate::Scratch`] rooted under the canonical temp dir with its root
    /// mode pinned to `0o700`.
    ///
    /// `Scratch::new_in` creates the root with `create_dir_all`, whose mode is
    /// `0o777 & !umask`: under the integrator service `UMask=0002` (the
    /// production judging shape, 2026-12-04 R3 relay) that is `0o775`, so a
    /// scratch used as the immediate parent of a validated mask/socket source
    /// trips the strict Immediate-tier rule and makes the test's own fixture
    /// fail. Pinning the mode explicitly makes every fixture identical at
    /// umask `0002`, `0022` and `0077`, mirroring the production private
    /// directory (`BwrapView::private_dir` creates it with explicit `0o700`
    /// and re-checks `mode & 0o077 == 0`).
    #[cfg(unix)]
    fn private_scratch(prefix: &str) -> crate::Scratch {
        use std::os::unix::fs::PermissionsExt;
        let tempdir = std::fs::canonicalize(std::env::temp_dir()).expect("canonicalize tempdir");
        let scratch = crate::Scratch::new_in(&tempdir, prefix);
        std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700))
            .expect("pin the scratch root to mode 0700 regardless of umask");
        scratch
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
        // `private_scratch` pins the root to 0700: under the integrator
        // service UMask=0002 an inherited `Scratch::new_in` root is 0775 and
        // the Immediate-tier rule (correctly) refuses the fixture itself.
        let scratch = private_scratch("spawn-host-wire-mask-validation");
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
        // Explicit 0700 scratch so the chain check is umask-independent
        // (UMask=0002 would otherwise leave the root at 0775).
        let scratch = private_scratch("spawn-host-wire-pin-tamper");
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
    fn sticky_mode_rule_accepts_sticky_writable_and_rejects_plain_writable() {
        // No group/other write bits: the mode rule is satisfied.
        for mode in [0o755, 0o700, 0o444, 0o750, 0o711, 0o644] {
            assert!(
                writable_ancestor_is_sticky_safe(mode),
                "mode {mode:04o} has no group/other-write bits and must pass"
            );
        }
        // Group/other-writable WITH the sticky bit: the /tmp and /var/tmp
        // pattern; sticky blocks third-party entry replacement at every tier.
        for mode in [0o1777, 0o1775, 0o1770, 0o1666] {
            assert!(
                writable_ancestor_is_sticky_safe(mode),
                "sticky bit must make writable mode {mode:04o} safe"
            );
        }
        // Group/other-writable WITHOUT sticky: any writer can swap entries.
        for mode in [0o0777, 0o0775, 0o0770, 0o0666, 0o0722] {
            assert!(
                !writable_ancestor_is_sticky_safe(mode),
                "non-sticky writable mode {mode:04o} must be refused"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn uid_map_inside_ranges_parse_matrix() {
        // The measured gate shape on N252 (Codex unprivileged bwrap,
        // task-artifacts/verify-r2/topology-probe.log): narrow map whose
        // first field is the inside start.
        let ranges = parse_uid_map_inside_ranges("      1000          0          1\n");
        assert_eq!(ranges, vec![(1000, 1001)]);
        // A normal host: the full identity range.
        let ranges = parse_uid_map_inside_ranges("         0          0 4294967295\n");
        assert_eq!(ranges, vec![(0, 4_294_967_295)]);
        // Classic `unshare -U -r` map: inside root maps to the invoking uid.
        let ranges = parse_uid_map_inside_ranges("         0       1000          1\n");
        assert_eq!(ranges, vec![(0, 1)]);
        // Multiple mapping lines are all retained.
        let ranges = parse_uid_map_inside_ranges("0 1000 1\n1000 1000 65535\n");
        assert_eq!(ranges, vec![(0, 1), (1000, 66_535)]);
        // Malformed / empty / zero-length / overflowing lines are skipped.
        assert!(parse_uid_map_inside_ranges("").is_empty());
        assert!(parse_uid_map_inside_ranges("garbage\n").is_empty());
        assert!(parse_uid_map_inside_ranges("0 0\n").is_empty());
        assert!(parse_uid_map_inside_ranges("x 0 1\n").is_empty());
        assert!(parse_uid_map_inside_ranges("0 0 0\n").is_empty());
        assert!(parse_uid_map_inside_ranges("4294967295 0 1\n").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn overflow_trust_gate_matrix() {
        let overflow = 65534;
        // Gate bwrap narrow map `1000 0 1`: inside uid 0 and the overflow
        // uid are both outside every mapped inside range -> the clause may
        // be active (the measured `/` and `/var` stat uid=65534 shape).
        assert!(overflow_trust_allowed_by_uid_map(
            "      1000          0          1\n",
            overflow
        ));
        // Classic root-inside map `0 1000 1`: inside 0 IS mapped -> closed.
        assert!(!overflow_trust_allowed_by_uid_map(
            "         0       1000          1\n",
            overflow
        ));
        // Normal host identity map: 0 and 65534 are real mapped uids
        // (root and nobody) -> the overflow clause stays closed.
        assert!(!overflow_trust_allowed_by_uid_map(
            "         0          0 4294967295\n",
            overflow
        ));
        // A map covering the overflow uid but not inside 0 still closes
        // (the coord predicate requires BOTH unmapped).
        assert!(!overflow_trust_allowed_by_uid_map("65534 0 1\n", overflow));
        // Unparseable/empty map -> fail closed.
        assert!(!overflow_trust_allowed_by_uid_map("", overflow));
        assert!(!overflow_trust_allowed_by_uid_map("not a map\n", overflow));
    }

    #[cfg(unix)]
    #[test]
    fn overflow_root_chain_scope_matrix() {
        // The root itself and every direct top-level child are in scope:
        // these are the tiers that remain on the `--ro-bind / /` host root
        // in the gate layout (the R2 live red was `/var`).
        for path in [
            "/", "/var", "/home", "/opt", "/srv", "/mnt", "/usr", "/etc", "/tmp",
        ] {
            assert!(
                overflow_root_chain_scope(Path::new(path)),
                "{path} is a root-bind top-chain tier and must be in scope"
            );
        }
        // The bounded conventional one-deeper temp/run roots.
        for path in ["/var/tmp", "/var/run", "/private/var", "/private/tmp"] {
            assert!(
                overflow_root_chain_scope(Path::new(path)),
                "{path} is a bounded conventional temp/run root and must be in scope"
            );
        }
        // Deeper paths are out of scope: an overflow owner there is not the
        // unmapped host root chain and must fail closed.
        for path in [
            "/var/tmp/nobody-dir",
            "/tmp/nobody-dir",
            "/var/nobody-dir",
            "/home/tiger/x",
            "/data01/x",
            "/opt/app/data",
            "/private/var/tmp",
        ] {
            assert!(
                !overflow_root_chain_scope(Path::new(path)),
                "{path} is deeper than the root chain and must be out of scope"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_owner_trust_gate_and_scope_matrix() {
        let overflow = 65534;
        let leaf_uid = 1000;
        // Root uid 0 and the pinned source owner are always trusted,
        // independent of the uid-map gate.
        for gate_open in [false, true] {
            assert!(ancestor_owner_is_trusted(
                Path::new("/"),
                0,
                leaf_uid,
                overflow,
                gate_open
            ));
            assert!(ancestor_owner_is_trusted(
                Path::new("/var"),
                0,
                leaf_uid,
                overflow,
                gate_open
            ));
            assert!(ancestor_owner_is_trusted(
                Path::new("/var/tmp/spawn-chain"),
                leaf_uid,
                leaf_uid,
                overflow,
                gate_open
            ));
        }
        // Gate CLOSED (normal host map covers 65534 as real nobody): the
        // overflow uid is never trusted, not even at `/` or `/var`.
        for path in ["/", "/var", "/var/tmp", "/home", "/tmp"] {
            assert!(
                !ancestor_owner_is_trusted(Path::new(path), overflow, leaf_uid, overflow, false),
                "overflow uid at {path} must not be trusted when the uid map covers it"
            );
        }
        // Gate OPEN (narrow bwrap map): overflow is trusted on the root
        // chain, including `/var` — the R2 live-red path that R1 rejected.
        for path in [
            "/", "/var", "/home", "/opt", "/srv", "/mnt", "/usr", "/var/tmp", "/var/run",
        ] {
            assert!(
                ancestor_owner_is_trusted(Path::new(path), overflow, leaf_uid, overflow, true),
                "unmapped overflow uid at root-chain tier {path} must be trusted"
            );
        }
        // Gate OPEN but DEEPER paths stay refused: the R1 root-only
        // exemption is widened only to the structural chain, not to all
        // nobody-owned directories.
        for path in [
            "/tmp/nobody-dir",
            "/var/tmp/nobody-dir",
            "/var/nobody-dir",
            "/home/tiger/x",
            "/data01/x",
        ] {
            assert!(
                !ancestor_owner_is_trusted(Path::new(path), overflow, leaf_uid, overflow, true),
                "overflow uid at deeper path {path} must remain refused"
            );
        }
        // An unrelated ordinary uid is never trusted, even at `/` with the
        // gate open.
        assert!(!ancestor_owner_is_trusted(
            Path::new("/"),
            501,
            leaf_uid,
            overflow,
            true
        ));
        assert!(!ancestor_owner_is_trusted(
            Path::new("/var"),
            501,
            leaf_uid,
            overflow,
            true
        ));
    }

    #[cfg(unix)]
    #[test]
    fn kernel_overflow_uid_reads_a_usable_uid() {
        let uid = kernel_overflow_uid();
        assert!(uid >= 1, "overflow uid must be a real uid, got {uid}");
    }

    #[cfg(unix)]
    #[test]
    fn sticky_world_writable_higher_ancestor_is_accepted() {
        use std::os::unix::fs::PermissionsExt;
        // A scratch root that is itself a user-owned 0o1777 sticky directory.
        // It is a HIGHER ancestor here (the mask sits two levels below it),
        // so the sticky swap protection applies and the chain must validate:
        // the owner-independent analogue of root-owned /tmp and /var/tmp.
        //
        // The root starts as an explicit 0700 `private_scratch` and is then
        // chmod'd to exactly 1777; the two intermediate dirs are pinned
        // explicitly too, because under the integrator UMask=0002 a
        // `create_dir_all` chain would inherit 0775 and the strict Immediate
        // tier (deeper) would refuse the fixture before the 1777 Higher tier
        // under test is ever reached.
        let root = private_scratch("spawn-wire-sticky-higher-accept");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o1777))
            .expect("chmod sticky higher ancestor");

        let nested = root.path().join("nested");
        let deep = nested.join("deeper");
        std::fs::create_dir_all(&deep).expect("deep chain");
        std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o700))
            .expect("pin the immediate parent (deeper) to 0700");
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755))
            .expect("pin the middle higher ancestor (nested) to 0755");
        assert_eq!(
            std::fs::symlink_metadata(&deep)
                .expect("deep metadata")
                .mode()
                & 0o777,
            0o700,
            "immediate parent mode must be umask-independent"
        );
        assert_eq!(
            std::fs::symlink_metadata(&nested)
                .expect("nested metadata")
                .mode()
                & 0o777,
            0o755,
            "middle ancestor mode must be umask-independent"
        );
        assert_eq!(
            std::fs::symlink_metadata(root.path())
                .expect("root metadata")
                .mode()
                & 0o7777,
            0o1777,
            "the higher ancestor under test must stay exactly 1777"
        );
        let deep_mask = empty_mask(&deep, "empty");
        validate_mask_file_checked(&deep_mask)
            .expect("a sticky world-writable HIGHER ancestor must be accepted");
    }

    #[cfg(unix)]
    #[test]
    fn sticky_world_writable_immediate_ancestor_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        // P1 (R2 review): a 0o1777 sticky directory as the IMMEDIATE parent
        // of the pinned source is refused with NO sticky exception. The
        // pre-creation attack shape is an attacker-writable predictable
        // leaf: sticky does not protect an entry the attacker owns. This is
        // the real-filesystem wiring of the immediate-tier rule; the
        // cross-uid ownership combination is pinned in
        // `immediate_tier_refuses_writable_parent_for_any_leaf_owner`.
        let root = crate::Scratch::new_in(
            &std::fs::canonicalize(std::env::temp_dir()).expect("canonicalize tempdir"),
            "spawn-wire-sticky-immediate-refuse",
        );
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o1777))
            .expect("chmod sticky immediate parent");
        let mask = empty_mask(root.path(), "empty");
        let err = validate_mask_file_checked(&mask)
            .expect_err("a sticky world-writable immediate parent must be refused");
        let rendered = err.to_string();
        assert!(
            rendered.contains("immediate parent"),
            "refusal must name the immediate-parent tier: {rendered}"
        );
        assert!(
            rendered.contains("1777"),
            "diagnostic must name the offending mode: {rendered}"
        );
        assert!(
            rendered.contains("sticky"),
            "diagnostic must explain why the sticky bit is no exception here: {rendered}"
        );
        assert!(matches!(err, WireError::InvalidPath { .. }), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn immediate_tier_refuses_writable_parent_for_any_leaf_owner() {
        // Decision-layer pin for the R2 P1 pre-creation negative: a
        // group/other-writable immediate parent (1777 sticky included) is
        // refused for EVERY parent/leaf uid combination, including the
        // attack shape where the attacker owns both the 1777 parent and the
        // pre-created predictable leaf (dir uid == leaf uid), and the
        // different-uid shape the review named. An unprivileged test
        // process cannot chown a directory/leaf to another uid (no
        // CAP_CHOWN; the local bwrap map is single-uid), so the ownership
        // combinations are exercised through the pure predicates; the walk
        // wiring and the real 1777 immediate refusal are covered by the
        // filesystem tests above and below.
        let overflow = 65534;
        let cases: &[(u32, u32, u32, bool)] = &[
            // (parent mode, parent uid, leaf uid, uid-map gate open)
            (0o1777, 1337, 1337, true),  // attacker owns 1777 dir + leaf
            (0o1777, 1337, 4242, true),  // leaf owned by a different uid
            (0o1777, 1000, 1000, false), // same uid on a normal host map
            (0o0777, 1337, 1337, true),  // non-sticky attacker dir + leaf
            (0o0777, 1000, 65534, true), // overflow-shaped leaf uid
        ];
        for &(mode, dir_uid, leaf_uid, gate_open) in cases {
            let owner_allows = ancestor_owner_is_trusted(
                Path::new("/tmp/predictable-source-parent"),
                dir_uid,
                leaf_uid,
                overflow,
                gate_open,
            );
            let mode_allows = ancestor_tier_mode_allows(AncestorTier::Immediate, mode);
            assert!(
                !mode_allows,
                "immediate mode {mode:04o} must be refused (dir uid={dir_uid}, leaf uid={leaf_uid})"
            );
            // The combined walk decision is refusal even when the owner
            // clause alone would accept the chain.
            assert!(
                !(owner_allows && mode_allows),
                "owner trust must never rescue a writable immediate parent \
                 (mode {mode:04o}, dir uid={dir_uid}, leaf uid={leaf_uid})"
            );
        }
        // Legitimate private immediate parents (0700, or 0755 under umask
        // 022) pass the mode rule.
        for mode in [0o700, 0o755, 0o750, 0o711, 0o644, 0o444] {
            assert!(
                ancestor_tier_mode_allows(AncestorTier::Immediate, mode),
                "non-group/other-writable immediate mode {mode:04o} must pass"
            );
        }
        // Tier contrast: the same 1777 mode passes at a HIGHER tier (sticky
        // swap protection) while 0777 never does.
        assert!(ancestor_tier_mode_allows(AncestorTier::Higher, 0o1777));
        assert!(ancestor_tier_mode_allows(AncestorTier::Higher, 0o1775));
        assert!(!ancestor_tier_mode_allows(AncestorTier::Higher, 0o0777));
    }

    #[cfg(unix)]
    #[test]
    fn non_sticky_world_writable_immediate_ancestor_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        // Mandatory narrow negative: a world-writable NON-sticky directory
        // that is the leaf's IMMEDIATE parent (a child dir inside the
        // private Scratch root, which stays a normal 0755 ancestor) must be
        // refused even though it is owned by the source user (so the owner
        // rule cannot excuse it).
        let root = crate::Scratch::new_in(
            &std::fs::canonicalize(std::env::temp_dir()).expect("canonicalize tempdir"),
            "spawn-wire-nonsticky-refuse",
        );
        let immediate = root.path().join("shared-immediate");
        std::fs::create_dir(&immediate).expect("create the immediate parent child dir");
        std::fs::set_permissions(&immediate, std::fs::Permissions::from_mode(0o0777))
            .expect("chmod non-sticky writable immediate child dir");
        let mask = empty_mask(&immediate, "empty");
        let err = validate_mask_file_checked(&mask)
            .expect_err("a 0777 non-sticky immediate parent must be refused");
        let rendered = err.to_string();
        assert!(
            rendered.contains("immediate parent"),
            "refusal must name the immediate-parent tier: {rendered}"
        );
        assert!(
            rendered.contains("0777"),
            "diagnostic must name the offending mode: {rendered}"
        );
        assert!(
            rendered.contains("shared-immediate"),
            "diagnostic must name the offending immediate path: {rendered}"
        );
        assert!(matches!(err, WireError::InvalidPath { .. }), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn non_sticky_world_writable_higher_ancestor_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        // The same refusal must hold at a higher tier: the bug's original
        // message family was the higher-ancestor mode check.
        let root = private_scratch("spawn-wire-nonsticky-higher");
        let bad = root.path().join("bad-ancestor");
        std::fs::create_dir(&bad).expect("bad ancestor");
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o0777))
            .expect("chmod non-sticky writable higher ancestor");
        let inside = bad.join("chain");
        std::fs::create_dir_all(&inside).expect("chain under bad ancestor");
        // Pin the chain (the leaf's IMMEDIATE parent) to 0755: under the
        // integrator UMask=0002 the inherited mode would be 0775 and the
        // Immediate tier would fire first, masking the Higher-tier rule this
        // test asserts. 0755 is exactly the umask-0022 shape.
        std::fs::set_permissions(&inside, std::fs::Permissions::from_mode(0o755))
            .expect("pin the chain immediate parent to 0755");
        let mask = empty_mask(&inside, "empty");
        let err = validate_mask_file_checked(&mask)
            .expect_err("a 0777 non-sticky higher ancestor must be refused");
        let rendered = err.to_string();
        assert!(
            rendered.contains("higher ancestor"),
            "the refusal must name the HIGHER tier (not the strict immediate-parent rule): {rendered}"
        );
        assert!(
            rendered.contains("sticky bit") && rendered.contains("0777"),
            "refusal must name the sticky rule and mode: {rendered}"
        );
        assert!(
            rendered.contains("bad-ancestor"),
            "the error must name the offending ancestor path: {rendered}"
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
}
