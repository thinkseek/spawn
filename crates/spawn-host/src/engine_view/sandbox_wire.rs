//! Native bubblewrap mount words and identity-pin verification for engine views.
//!
//! This is the host-local, serde-free port of the sandbox wire contract. Keep
//! every validation and diagnostic identical to the published `spawn-sandbox`
//! implementation: these checks are the launch boundary, not a convenience
//! serializer.

use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
pub(super) enum WireError {
    /// A mount or working directory path is invalid (relative, empty, or contains NUL).
    InvalidPath {
        /// Offending path string.
        path: String,
        /// Explanation.
        reason: String,
    },
    /// Requested isolation or backend feature is unsupported on this host.
    #[cfg(not(unix))]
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
            #[cfg(not(unix))]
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
        }
    }
    Ok(())
}
