//! Native bubblewrap mount words and identity-pin verification for engine views.

use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WireMount {
    RoBind {
        src: PathBuf,
        dst: PathBuf,
    },
    RoBindTry {
        src: PathBuf,
        dst: PathBuf,
    },
    RwBind {
        src: PathBuf,
        dst: PathBuf,
    },
    Dir {
        dst: PathBuf,
    },
    RemountRo {
        dst: PathBuf,
    },
    Tmpfs {
        dst: PathBuf,
        size_bytes: Option<u64>,
    },
    MaskFile {
        empty_file: PathBuf,
        dst: PathBuf,
    },
    Dev,
    Proc,
    Symlink {
        target: PathBuf,
        link: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WireError {
    InvalidPath {
        path: String,
        reason: String,
    },
    #[cfg(not(unix))]
    UnsupportedOnHost(String),
    BackendValidation(String),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPath { path, reason } => {
                write!(f, "invalid sandbox path `{path}`: {reason}")
            }
            #[cfg(not(unix))]
            Self::UnsupportedOnHost(reason) => {
                write!(f, "sandbox backend unsupported on host: {reason}")
            }
            Self::BackendValidation(reason) => {
                write!(f, "sandbox backend validation error: {reason}")
            }
        }
    }
}

impl std::error::Error for WireError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PinnedMount {
    pub(super) src: PathBuf,
    pub(super) dst: PathBuf,
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) uid: u32,
    pub(super) mode: u32,
}

fn push_pair(
    args: &mut Vec<OsString>,
    flag: &str,
    src: &Path,
    dst: &Path,
) -> Result<(), WireError> {
    let (s, d) = (normalize_abs_path(src)?, normalize_abs_path(dst)?);
    args.extend([OsString::from(flag), s.into_os_string(), d.into_os_string()]);
    Ok(())
}

fn push_one(args: &mut Vec<OsString>, flag: &str, dst: &Path) -> Result<(), WireError> {
    let d = normalize_abs_path(dst)?;
    args.extend([OsString::from(flag), d.into_os_string()]);
    Ok(())
}

pub(super) fn emit_mount_args_os(
    mounts: &[WireMount],
    args: &mut Vec<OsString>,
) -> Result<Vec<PinnedMount>, WireError> {
    let mut pins = Vec::new();
    for mount in mounts {
        match mount {
            WireMount::RoBind { src, dst } => push_pair(args, "--ro-bind", src, dst)?,
            WireMount::RoBindTry { src, dst } => push_pair(args, "--ro-bind-try", src, dst)?,
            WireMount::RwBind { src, dst } => {
                let (s, d) = (normalize_abs_path(src)?, normalize_abs_path(dst)?);
                if d.as_os_str() == "/" {
                    return Err(invalid_path(
                        Path::new("/"),
                        "refusing writable mount of `/` root (normalized destination)",
                    ));
                }
                args.extend([
                    OsString::from("--bind"),
                    s.into_os_string(),
                    d.into_os_string(),
                ]);
            }
            WireMount::Dir { dst } => push_one(args, "--dir", dst)?,
            WireMount::RemountRo { dst } => push_one(args, "--remount-ro", dst)?,
            WireMount::Tmpfs { dst, size_bytes } => {
                let d = normalize_abs_path(dst)?;
                if let Some(sz) = size_bytes {
                    args.extend([OsString::from("--size"), OsString::from(sz.to_string())]);
                }
                args.extend([OsString::from("--tmpfs"), d.into_os_string()]);
            }
            WireMount::MaskFile { empty_file, dst } => {
                let (empty, meta) = validate_mask_file_checked(empty_file)?;
                let d = normalize_abs_path(dst)?;
                args.extend([
                    OsString::from("--ro-bind"),
                    empty.as_os_str().to_owned(),
                    d.as_os_str().to_owned(),
                ]);
                pins.push(pin_from_metadata(&empty, &d, &meta));
            }
            WireMount::Dev => args.extend([OsString::from("--dev"), OsString::from("/dev")]),
            WireMount::Proc => args.extend([OsString::from("--proc"), OsString::from("/proc")]),
            WireMount::Symlink { target, link } => {
                let tb = target.as_os_str().as_encoded_bytes();
                if tb.is_empty() || tb.contains(&0) {
                    return Err(invalid_path(
                        target,
                        "symlink target is empty or contains a NUL byte",
                    ));
                }
                let l = normalize_abs_path(link)?;
                args.extend([
                    OsString::from("--symlink"),
                    target.as_os_str().to_owned(),
                    l.into_os_string(),
                ]);
            }
        }
    }
    Ok(pins)
}

fn pin_from_metadata(src: &Path, dst: &Path, meta: &std::fs::Metadata) -> PinnedMount {
    #[cfg(unix)]
    let (dev, ino, uid, mode) = (meta.dev(), meta.ino(), meta.uid(), meta.mode());
    #[cfg(not(unix))]
    let (dev, ino, uid, mode) = {
        let _ = meta;
        (0, 0, 0, 0)
    };
    PinnedMount {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        dev,
        ino,
        uid,
        mode,
    }
}

pub(super) fn validate_mask_file_checked(
    empty_file: &Path,
) -> Result<(PathBuf, std::fs::Metadata), WireError> {
    let normalized = normalize_abs_path(empty_file)?;
    if normalized == Path::new("/") || normalized == Path::new("/dev/null") {
        return Err(invalid_path(
            &normalized,
            "MaskFile must use a real 0444 empty regular file, never /dev/null",
        ));
    }
    let metadata = std::fs::symlink_metadata(&normalized).map_err(|err| {
        invalid_path(
            &normalized,
            format!("mask empty file cannot be stat'd with symlink_metadata: {err}"),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(invalid_path(
            &normalized,
            "mask empty file must be a regular non-symlink file (symlinks, directories, \
             FIFOs, and devices are rejected)",
        ));
    }
    if metadata.len() != 0 {
        return Err(invalid_path(
            &normalized,
            "mask empty file must be zero bytes",
        ));
    }
    #[cfg(unix)]
    if metadata.mode() & 0o7777 != 0o444 {
        return Err(invalid_path(
            &normalized,
            format!(
                "mask empty file must have permission bits exactly 0o444, got {:04o}; \
                 modes such as 0o400/0o555/0o4444 or any writable/setuid bit are rejected",
                metadata.mode() & 0o7777
            ),
        ));
    }
    validate_trusted_ancestor_chain(&normalized, &metadata)?;
    Ok((normalized, metadata))
}

pub(super) fn normalize_abs_path(path: &Path) -> Result<PathBuf, WireError> {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return Err(invalid_path(path, "path is empty"));
    }
    if raw.contains(&0) {
        return Err(invalid_path(path, "path contains a NUL byte"));
    }
    if !path.is_absolute() {
        return Err(invalid_path(path, "sandbox path must be absolute"));
    }
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::RootDir => normalized.push("/"),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(invalid_path(
                    path,
                    "sandbox path must not contain '..' components",
                ));
            }
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::Prefix(_) => {
                return Err(invalid_path(path, "unsupported path prefix"));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push("/");
    }
    Ok(normalized)
}

fn invalid_path(path: &Path, reason: impl std::fmt::Display) -> WireError {
    WireError::InvalidPath {
        path: path.to_string_lossy().into_owned(),
        reason: reason.to_string(),
    }
}

#[cfg(unix)]
fn overflow_uid_is_unmapped(overflow_uid: u32) -> bool {
    let Ok(text) = std::fs::read_to_string("/proc/self/uid_map") else {
        return false;
    };
    let ranges: Vec<(u32, u32)> = text
        .lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let inside = f.next()?.parse::<u32>().ok()?;
            let _outside = f.next()?;
            let len = f.next()?.parse::<u32>().ok()?;
            (len > 0).then(|| inside.checked_add(len).map(|end| (inside, end)))?
        })
        .collect();
    let mapped = |u: u32| ranges.iter().any(|&(s, e)| s <= u && u < e);
    !ranges.is_empty() && !mapped(0) && !mapped(overflow_uid)
}

#[cfg(unix)]
fn overflow_root_chain_scope(path: &Path) -> bool {
    path.as_os_str() == "/"
        || path.parent().is_some_and(|p| p.as_os_str() == "/")
        || matches!(
            path.to_str(),
            Some("/var/tmp" | "/var/run" | "/private/var" | "/private/tmp")
        )
}

#[cfg(unix)]
fn check_ancestor_owner_and_mode(
    current: &Path,
    meta: &std::fs::Metadata,
    immediate: bool,
    leaf_uid: u32,
    overflow_uid: u32,
    overflow_unmapped: bool,
) -> Result<(), WireError> {
    let uid = meta.uid();
    let owner_ok = uid == 0
        || uid == leaf_uid
        || (overflow_unmapped && uid == overflow_uid && overflow_root_chain_scope(current));
    if !owner_ok {
        let clause = if overflow_unmapped {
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
        return Err(invalid_path(
            current,
            format!(
                "ancestor directory must be owned by root or the pinned source owner \
                 (directory uid={uid}, source uid={leaf_uid}){clause}"
            ),
        ));
    }
    let mode = meta.mode();
    let mode_ok = if immediate {
        (mode & 0o022) == 0
    } else {
        (mode & 0o022) == 0 || (mode & 0o1000) != 0
    };
    if !mode_ok {
        let reason = if immediate {
            format!(
                "the immediate parent of the pinned source is group/other-writable (mode {:04o}); \
                 the immediate parent must have no group/other write bits and the sticky bit is \
                 no exception here: a writer can pre-create the predictable source leaf as their \
                 own entry, and sticky does not protect an entry its own owner created. Refuse \
                 the pinned mount source",
                mode & 0o7777
            )
        } else {
            format!(
                "higher ancestor directory is group/other-writable (mode {:04o}) without the \
                 sticky bit (0o1000); in a non-sticky writable directory any user can rename or \
                 replace the pinned mount source, so the chain is refused (sticky world-writable \
                 roots such as /tmp and /var/tmp are accepted at higher tiers)",
                mode & 0o7777
            )
        };
        return Err(invalid_path(current, reason));
    }
    Ok(())
}

pub(super) fn validate_trusted_ancestor_chain(
    leaf: &Path,
    leaf_meta: &std::fs::Metadata,
) -> Result<(), WireError> {
    #[cfg(unix)]
    {
        let leaf_uid = leaf_meta.uid();
        let overflow_uid = std::fs::read_to_string("/proc/sys/kernel/overflowuid")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(65534);
        let overflow_unmapped = overflow_uid_is_unmapped(overflow_uid);
        let mut current = leaf
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let mut immediate = true;
        loop {
            let meta = std::fs::symlink_metadata(&current).map_err(|err| {
                invalid_path(
                    &current,
                    format!("trusted ancestor chain cannot stat directory: {err}"),
                )
            })?;
            if !meta.file_type().is_dir() {
                return Err(invalid_path(
                    &current,
                    "ancestor in the trusted chain is not a real directory (a symlink component?)",
                ));
            }
            let canonical = std::fs::canonicalize(&current).map_err(|err| {
                invalid_path(
                    &current,
                    format!("trusted ancestor chain cannot canonicalize directory: {err}"),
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
            check_ancestor_owner_and_mode(
                &current,
                &meta,
                immediate,
                leaf_uid,
                overflow_uid,
                overflow_unmapped,
            )?;
            if current.as_os_str() == "/" {
                break;
            }
            let Some(parent) = current.parent() else {
                break;
            };
            current = parent.to_path_buf();
            immediate = false;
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

pub(super) fn verify_pinned_mounts_list(pins: &[PinnedMount]) -> Result<(), WireError> {
    for pin in pins {
        let meta = std::fs::symlink_metadata(&pin.src).map_err(|err| {
            invalid_path(
                &pin.src,
                format!("pinned mount source cannot be stat'd: {err}"),
            )
        })?;
        validate_trusted_ancestor_chain(&pin.src, &meta)?;
        #[cfg(unix)]
        if meta.dev() != pin.dev
            || meta.ino() != pin.ino
            || meta.uid() != pin.uid
            || meta.mode() != pin.mode
        {
            return Err(WireError::BackendValidation(format!(
                "pinned mask file source `{}` identity changed since planning \
                 (planned dev={} ino={} uid={} mode={:04o}; now \
                 dev={} ino={} uid={} mode={:04o}); refusing to launch \
                 the swapped mount source",
                pin.src.display(),
                pin.dev,
                pin.ino,
                pin.uid,
                pin.mode & 0o7777,
                meta.dev(),
                meta.ino(),
                meta.uid(),
                meta.mode() & 0o7777,
            )));
        }
        if !meta.file_type().is_file() || meta.len() != 0 || meta.mode() & 0o7777 != 0o444 {
            return Err(invalid_path(
                &pin.src,
                "pinned MaskFile source is no longer an empty 0o444 regular file",
            ));
        }
    }
    Ok(())
}
