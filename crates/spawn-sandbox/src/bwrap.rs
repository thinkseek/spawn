//! Bubblewrap (`bwrap`) backend planner with optional `systemd-run` cgroup v2 wrapper.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use crate::backend::{ExecutionPlan, PinnedMount, PinnedMountKind, SandboxBackend, SandboxError};
use crate::isolation::{NetworkPolicy, SeccompProfile};
use crate::profile::{
    MountSpec, SandboxProfile, normalize_abs_path, validate_trusted_ancestor_chain,
    validate_unix_socket_source,
};

/// Bubblewrap (`bwrap`) backend unifying `engine_view`, `sandbox.sh`, and `gate.sh`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BwrapBackend {
    /// Path to `bwrap` executable.
    pub bwrap_program: PathBuf,
    /// Optional path to `systemd-run` when cgroup v2 limits or delegation are active.
    pub systemd_run_program: PathBuf,
    /// Wrap the bwrap argv in `systemd-run --user --scope` when a cgroup plan
    /// exists. When `false`, any requested resource limit is rejected fail-closed
    /// because plain bwrap cannot enforce cgroup v2 properties.
    pub systemd_scope: bool,
}

impl Default for BwrapBackend {
    fn default() -> Self {
        Self {
            bwrap_program: PathBuf::from("bwrap"),
            systemd_run_program: PathBuf::from("systemd-run"),
            systemd_scope: true,
        }
    }
}

impl SandboxBackend for BwrapBackend {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn plan(&self, profile: &SandboxProfile) -> Result<ExecutionPlan, SandboxError> {
        if profile.command.is_empty() {
            return Err(SandboxError::BackendValidation(
                "sandbox command cannot be empty".to_string(),
            ));
        }
        // `LimitNOFILE=` is a systemd *service* property: `systemd-run
        // --user --scope` rejects it for transient scopes, and plain bwrap
        // has no rlimit flag for RLIMIT_NOFILE. Fail closed before compiling
        // anything instead of silently dropping the requested descriptor cap.
        if profile.limits.nofile_limit.is_some() {
            return Err(SandboxError::UnsupportedOnHost(
                "ResourceLimits.nofile_limit is not enforceable by the bwrap \
                 backend: `systemd-run --scope` rejects `LimitNOFILE=` (a \
                 .service-only property) and bwrap cannot set RLIMIT_NOFILE; \
                 remove nofile_limit or enforce the descriptor limit in the \
                 process launcher"
                    .to_string(),
            ));
        }
        // P2-2 (Codex R3): named cgroup subtree delegation is not provisioned
        // by this planner. Reject before emitting any argv rather than
        // producing a `Delegate=yes` property for a subtree that does not
        // exist. `ResourceLimits::compile_cgroup_plan` applies the same rule.
        if let Some(subtree) = &profile.limits.delegate_cgroup_subtree {
            return Err(SandboxError::UnsupportedOnHost(format!(
                "named cgroup subtree delegation (`delegate_cgroup_subtree = \
                 Some({subtree:?})`) is not implemented: the planner cannot \
                 provision the delegated subtree; remove the delegate request \
                 or use a backend that creates and delegates the cgroup"
            )));
        }
        let workdir = match &profile.workdir {
            Some(dir) => Some(normalize_abs_path(dir)?),
            None => None,
        };
        profile.env.validate()?;
        ensure_isolation_supported(profile)?;

        let has_writable = profile
            .mounts
            .iter()
            .any(|m| matches!(m, MountSpec::RwBind { .. } | MountSpec::Tmpfs { .. }));
        if !has_writable {
            return Err(SandboxError::MissingWritableRoot);
        }

        // Native OsString argv end-to-end: paths with arbitrary (non-UTF-8)
        // bytes are never rounded through `to_string_lossy` in argv construction.
        // Emission also validates and records identity pins for MaskFile and
        // UnixSocketBind sources.
        let mut bwrap_args = Vec::new();
        let pinned_mounts = emit_mount_args_os(&profile.mounts, &mut bwrap_args)?;

        // Mount-order/layout contract: a later generic bind must not land on
        // or above an earlier non-root Tmpfs shield (that would stack a host
        // tree over the shield and defeat it).
        validate_final_mount_layout(&profile.mounts)?;
        // Host-socket masking: refuse wholesale root binds, enforce the
        // allow list for explicit socket pins, and recursively audit every
        // directory-mounted tree for unallowlisted sockets.
        enforce_socket_mask(profile)?;

        append_isolation_args(profile, &mut bwrap_args);
        if profile.env.clear_env {
            bwrap_args.push(OsString::from("--clearenv"));
        }
        for key in &profile.env.unset_vars {
            bwrap_args.push(OsString::from("--unsetenv"));
            bwrap_args.push(OsString::from(key));
        }
        for (key, val) in &profile.env.vars {
            bwrap_args.push(OsString::from("--setenv"));
            bwrap_args.push(OsString::from(key));
            bwrap_args.push(OsString::from(val));
        }
        if let Some(dir) = &workdir {
            bwrap_args.push(OsString::from("--chdir"));
            bwrap_args.push(dir.as_os_str().to_owned());
        }
        bwrap_args.push(OsString::from("--"));
        bwrap_args.extend(profile.command.iter().cloned().map(OsString::from));

        // Plain bwrap has no cgroup enforcement; a limit field without the
        // systemd scope wrapper must fail closed rather than silently ignore it.
        if !self.systemd_scope && profile.limits.has_any_limit() {
            return Err(SandboxError::UnsupportedOnHost(
                "resource limits require the systemd-run scope wrapper \
                 (BwrapBackend.systemd_scope = true); direct bwrap cannot enforce cgroup limits"
                    .to_string(),
            ));
        }

        let cgroup = profile.limits.compile_cgroup_plan(&profile.name)?;
        let (program, argv) = wrap_with_systemd(self, cgroup.as_ref(), bwrap_args);

        Ok(ExecutionPlan {
            program,
            argv,
            env: BTreeMap::new(),
            workdir: profile.workdir.clone(),
            cgroup,
            // Every requested control is either compiled into argv above or
            // rejected by `ensure_isolation_supported` / the mount enforcement
            // passes; there are no notes-only enforcement claims.
            notes: Vec::new(),
            pinned_mounts,
        })
    }
}

/// Reject isolation requests that this planner cannot compile into real
/// bwrap enforcement.
///
/// The bwrap argv stream emitted here covers PID namespace, parent-death
/// signaling, user namespace mapping, terminal-session isolation
/// (`--new-session`), and network namespace mode. Host Unix-socket masking is
/// compiled by [`enforce_socket_mask`] (FHS root set, shield ordering, socket
/// audit and pinned socket binds). Landlock rules, seccomp-BPF profiles, and
/// `PR_SET_DUMPABLE` are NOT emitted by this planner; accepting them would
/// produce a plan that looks isolated while the control is absent, so the
/// plan fails closed with [`SandboxError::UnsupportedOnHost`].
fn ensure_isolation_supported(profile: &SandboxProfile) -> Result<(), SandboxError> {
    let isolation = &profile.isolation;
    if isolation.landlock.enabled {
        return Err(SandboxError::UnsupportedOnHost(
            "Landlock rules are not compiled into the bwrap plan; use a backend \
             that applies Landlock or disable `landlock.enabled`"
                .to_string(),
        ));
    }
    if isolation.seccomp != SeccompProfile::Disabled {
        return Err(SandboxError::UnsupportedOnHost(format!(
            "seccomp profile `{:?}` is not compiled into the bwrap plan; bwrap \
             does not emit a seccomp-BPF filter from this planner",
            isolation.seccomp
        )));
    }
    if isolation.undumpable {
        return Err(SandboxError::UnsupportedOnHost(
            "non-dumpable (`PR_SET_DUMPABLE=0`) is not compiled into the bwrap \
             plan; disable `undumpable` or use a backend that sets it"
                .to_string(),
        ));
    }
    if isolation.network == NetworkPolicy::HostLoopbackRelayOnly {
        return Err(SandboxError::UnsupportedOnHost(
            "HostLoopbackRelayOnly network mode is not compiled into the bwrap \
             plan (the relay is a host-side policy, not a bwrap flag); use \
             LoopbackOnly or Inherited"
                .to_string(),
        ));
    }
    Ok(())
}

/// Validate and serialize `mounts` into native bubblewrap CLI arguments
/// ([`OsString`], so non-UTF-8 paths are preserved byte-for-byte).
///
/// Every path is lexically normalized through
/// [`crate::profile::normalize_abs_path`] so equivalent spellings
/// (`//`, `/./`, `/foo//bar`) cannot bypass root checks. Writable binds onto
/// the normalized root `/` are refused. [`MountSpec::MaskFile`] sources are
/// validated by [`validate_mask_file_checked`] and
/// [`MountSpec::UnixSocketBind`] sources by the private
/// `validate_unix_socket_source` helper; both produce an identity-pinned
/// [`PinnedMount`] that [`ExecutionPlan::verify_pinned_mounts`] re-checks
/// before launch.
///
/// Returns the pins in mount order (one per MaskFile/UnixSocketBind).
pub fn emit_mount_args_os(
    mounts: &[MountSpec],
    args: &mut Vec<OsString>,
) -> Result<Vec<PinnedMount>, SandboxError> {
    let mut pins = Vec::new();
    for mount in mounts {
        match mount {
            MountSpec::RoBind { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            MountSpec::RoBindTry { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind-try"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            MountSpec::RwBind { src, dst } => {
                let s = normalize_abs_path(src)?;
                let d = normalize_abs_path(dst)?;
                if d.as_os_str() == "/" {
                    return Err(SandboxError::InvalidPath {
                        path: "/".to_string(),
                        reason: "refusing writable mount of `/` root (normalized destination)"
                            .to_string(),
                    });
                }
                args.push(OsString::from("--bind"));
                args.push(s.into_os_string());
                args.push(d.into_os_string());
            }
            MountSpec::Dir { dst } => {
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--dir"));
                args.push(d.into_os_string());
            }
            MountSpec::RemountRo { dst } => {
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--remount-ro"));
                args.push(d.into_os_string());
            }
            MountSpec::Tmpfs { dst, size_bytes } => {
                let d = normalize_abs_path(dst)?;
                if let Some(sz) = size_bytes {
                    args.push(OsString::from("--size"));
                    args.push(OsString::from(sz.to_string()));
                }
                args.push(OsString::from("--tmpfs"));
                args.push(d.into_os_string());
            }
            MountSpec::MaskFile { empty_file, dst } => {
                let (empty, metadata) = validate_mask_file_checked(empty_file)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind"));
                args.push(empty.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::MaskFile,
                    &empty,
                    &d,
                    &metadata,
                ));
            }
            MountSpec::UnixSocketBind { src, dst } => {
                let (s, metadata) = validate_unix_socket_source(src)?;
                let d = normalize_abs_path(dst)?;
                args.push(OsString::from("--ro-bind"));
                args.push(s.as_os_str().to_owned());
                args.push(d.as_os_str().to_owned());
                pins.push(pin_from_metadata(
                    PinnedMountKind::UnixSocket,
                    &s,
                    &d,
                    &metadata,
                ));
            }
            MountSpec::Dev => {
                args.push(OsString::from("--dev"));
                args.push(OsString::from("/dev"));
            }
            MountSpec::Proc => {
                args.push(OsString::from("--proc"));
                args.push(OsString::from("/proc"));
            }
            MountSpec::Symlink { target, link } => {
                let target_bytes = target.as_os_str().as_encoded_bytes();
                if target_bytes.is_empty() || target_bytes.contains(&0) {
                    return Err(SandboxError::InvalidPath {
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

/// Validate and serialize `mounts` into bubblewrap CLI flag pairs as UTF-8
/// [`String`]s.
///
/// This is the String-view entry point used by callers that still speak
/// `Vec<String>` (the spawn-host `Plan` words and its existing test modules).
/// The [`BwrapBackend`] planner itself uses the OsString-native
/// [`emit_mount_args_os`] core so non-UTF-8 paths survive planning; the
/// identity pins produced by the core are discarded here because the String
/// word stream is the legacy engine-view path whose launch is executed by
/// `BwrapView::wrap`. Every emitted argument must be valid UTF-8 for this
/// wrapper; a non-UTF-8 argument fails with [`SandboxError::InvalidPath`]
/// rather than being lossily corrupted.
pub fn emit_mount_args(
    mounts: &[MountSpec],
    bwrap_args: &mut Vec<String>,
) -> Result<(), SandboxError> {
    let mut os_args = Vec::new();
    emit_mount_args_os(mounts, &mut os_args)?;
    for arg in os_args {
        bwrap_args.push(arg.into_string().map_err(|raw| {
            SandboxError::InvalidPath {
                path: raw.to_string_lossy().into_owned(),
                reason: "bwrap argument is not valid UTF-8; use the OsString-native \
                     BwrapBackend plan for non-UTF-8 paths"
                    .to_string(),
            }
        })?);
    }
    Ok(())
}

/// Build an identity pin from source metadata (Unix `dev`/`ino`/`uid`/`mode`).
fn pin_from_metadata(
    kind: PinnedMountKind,
    src: &Path,
    dst: &Path,
    metadata: &std::fs::Metadata,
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
        }
    }
}

/// Validate the empty regular file used to shadow a secret file via
/// `--ro-bind empty_file dst`.
///
/// This is the String-path convenience wrapper over
/// [`validate_mask_file_checked`]; it returns only the normalized source path.
pub fn validate_empty_mask_file(empty_file: &Path) -> Result<PathBuf, SandboxError> {
    validate_mask_file_checked(empty_file).map(|(normalized, _)| normalized)
}

/// Strictly validate a MaskFile source and return its normalized path plus
/// metadata for identity pinning.
///
/// The file must:
/// - be an absolute lexical path (normalized, no `..`/NUL);
/// - not be `/` or `/dev/null` (which is a character device and would make the
///   mask silently read as EOF in a way that diverges from a real empty file);
/// - exist and be a regular file according to `symlink_metadata` (so symlinks,
///   directories, FIFOs, and devices are rejected without following links);
/// - have length zero;
/// - have permission bits exactly `0o444` (read-only for everyone, no owner
///   write and no setuid/setgid/sticky bits in the low nine bits);
/// - pass the shared private `validate_trusted_ancestor_chain` (real
///   directory ancestors, no symlink components, sound ownership and mode).
pub fn validate_mask_file_checked(
    empty_file: &Path,
) -> Result<(PathBuf, std::fs::Metadata), SandboxError> {
    let normalized = normalize_abs_path(empty_file)?;
    let rendered = normalized.to_string_lossy().into_owned();
    if normalized == Path::new("/") || normalized == Path::new("/dev/null") {
        return Err(SandboxError::InvalidPath {
            path: rendered,
            reason: "MaskFile must use a real 0444 empty regular file, never /dev/null".to_string(),
        });
    }
    let metadata =
        std::fs::symlink_metadata(&normalized).map_err(|error| SandboxError::InvalidPath {
            path: rendered.clone(),
            reason: format!("mask empty file cannot be stat'd with symlink_metadata: {error}"),
        })?;
    if !metadata.file_type().is_file() {
        return Err(SandboxError::InvalidPath {
            path: rendered,
            reason: "mask empty file must be a regular non-symlink file (symlinks, directories, \
                     FIFOs, and devices are rejected)"
                .to_string(),
        });
    }
    if metadata.len() != 0 {
        return Err(SandboxError::InvalidPath {
            path: rendered,
            reason: "mask empty file must be zero bytes".to_string(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = metadata.mode();
        if mode & 0o777 != 0o444 {
            return Err(SandboxError::InvalidPath {
                path: rendered,
                reason: format!(
                    "mask empty file must have permission bits exactly 0o444, got {:04o}; \
                     modes such as 0o400/0o555 or any writable bit are rejected",
                    mode & 0o7777
                ),
            });
        }
    }
    validate_trusted_ancestor_chain(&normalized, &metadata)?;
    Ok((normalized, metadata))
}

/// Validate the mount ordering contract for non-root Tmpfs shields.
///
/// Every Tmpfs whose normalized destination is not `/` is recorded as a shield
/// with its mount index. A later generic bind (`RoBind`/`RoBindTry`/`RwBind`)
/// whose normalized destination equals a shield or is a component-wise ancestor
/// of one is rejected: stacking a host tree at the shield root or above it
/// would hide the shield and re-expose the runtime/home paths it exists to
/// protect. Descendant binds (the gate workspace under `/tmp/...`, a PG socket
/// file under `/run/...`) are the intended stacking and pass.
fn validate_final_mount_layout(mounts: &[MountSpec]) -> Result<(), SandboxError> {
    let mut shields: Vec<(usize, PathBuf)> = Vec::new();
    for (idx, mount) in mounts.iter().enumerate() {
        if let MountSpec::Tmpfs { dst, .. } = mount {
            let d = normalize_abs_path(dst)?;
            if d.as_os_str() != "/" {
                shields.push((idx, d));
            }
        }
    }
    for (idx, mount) in mounts.iter().enumerate() {
        let dst = match mount {
            MountSpec::RoBind { dst, .. }
            | MountSpec::RoBindTry { dst, .. }
            | MountSpec::RwBind { dst, .. } => normalize_abs_path(dst)?,
            _ => continue,
        };
        for (shield_idx, shield) in &shields {
            if *shield_idx >= idx {
                continue;
            }
            if dst == *shield || shield.starts_with(&dst) {
                return Err(SandboxError::InvalidPath {
                    path: dst.to_string_lossy().into_owned(),
                    reason: format!(
                        "mount at index {idx} destination `{}` equals or is an ancestor of the \
                         earlier non-root Tmpfs shield at index {shield_idx} (`{}`); a later bind \
                         over a shield root would defeat runtime/home shielding",
                        dst.display(),
                        shield.display()
                    ),
                });
            }
        }
    }
    Ok(())
}

/// The seven immutable FHS root trees that gate profiles bind via
/// `--ro-bind-try`. They are OS package trees and are skipped by the socket
/// audit (the eighth root, `/etc`, is audited defensively with permission
/// denials tolerated at every level).
const FHS_AUDIT_SKIP_ROOTS: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/libx32",
];

/// A directory bind collected for the socket audit, with normalized host and
/// sandbox destinations and its position in the mount list (used to decide
/// whether a later shield or mask covers a discovered socket).
struct DirBind {
    idx: usize,
    src: PathBuf,
    dst: PathBuf,
}

/// Enforce [`crate::isolation::SocketMaskPolicy::mask_host_sockets`] for a
/// planned profile.
///
/// - A wholesale `RoBind { /, / }` is rejected with
///   [`SandboxError::UnsupportedOnHost`]: per-socket auditing of the whole
///   root is not the gate model; gate presets use the FHS root set plus
///   explicit shields.
/// - Every explicit [`MountSpec::UnixSocketBind`] source must be present in
///   `socket_mask.allow_sockets` (normalized).
/// - Every directory bind is recursively audited for Unix socket inodes
///   (non-following walk). Sockets that are allowlisted, or that are covered
///   by a LATER Tmpfs over an ancestor destination or a later MaskFile at the
///   exact sandbox destination, are accepted; any other socket fails the plan
///   with [`SandboxError::BackendValidation`].
fn enforce_socket_mask(profile: &SandboxProfile) -> Result<(), SandboxError> {
    let policy = &profile.isolation.socket_mask;
    if !policy.mask_host_sockets {
        return Ok(());
    }

    for mount in &profile.mounts {
        if let MountSpec::RoBind { src, dst } = mount {
            let src_norm = normalize_abs_path(src)?;
            let dst_norm = normalize_abs_path(dst)?;
            if src_norm.as_os_str() == "/" && dst_norm.as_os_str() == "/" {
                return Err(SandboxError::UnsupportedOnHost(
                    "host socket masking cannot be combined with a wholesale `--ro-bind / /`; \
                     use the eight FHS RoBindTry roots (/usr /bin /sbin /lib /lib64 /lib32 \
                     /libx32 /etc) with explicit /tmp /var/tmp /run /var/run and home shields, \
                     or allowlist the specific socket"
                        .to_string(),
                ));
            }
        }
    }

    let allow: BTreeSet<PathBuf> = policy
        .allow_sockets
        .iter()
        .map(|path| normalize_abs_path(path))
        .collect::<Result<_, _>>()?;

    for mount in &profile.mounts {
        if let MountSpec::UnixSocketBind { src, .. } = mount {
            let src_norm = normalize_abs_path(src)?;
            if !allow.contains(&src_norm) {
                return Err(SandboxError::BackendValidation(format!(
                    "UnixSocketBind source `{}` is not listed in socket_mask.allow_sockets while \
                     mask_host_sockets is enabled; add the exact socket path to the allow list",
                    src_norm.display()
                )));
            }
        }
    }

    let mut dir_binds = Vec::new();
    for (idx, mount) in profile.mounts.iter().enumerate() {
        let (MountSpec::RoBind { src, dst }
        | MountSpec::RoBindTry { src, dst }
        | MountSpec::RwBind { src, dst }) = mount
        else {
            continue;
        };
        dir_binds.push(DirBind {
            idx,
            src: normalize_abs_path(src)?,
            dst: normalize_abs_path(dst)?,
        });
    }

    for bind in &dir_binds {
        if FHS_AUDIT_SKIP_ROOTS
            .iter()
            .any(|root| bind.src == Path::new(root))
        {
            continue;
        }
        // `/etc` is audited defensively but may contain root-only directories
        // (e.g. `/etc/ssl/private`); a PermissionDenied there must not fail the
        // gate. Every user tree fails closed on unreadable directories.
        let tolerate_denied = bind.src == Path::new("/etc");
        let sockets = audit_tree_sockets(&bind.src, tolerate_denied)?;
        for host_socket in sockets {
            let relative = host_socket.strip_prefix(&bind.src).unwrap_or(Path::new(""));
            let sandbox_socket = bind.dst.join(relative);
            let host_norm = normalize_abs_path(&host_socket).unwrap_or(host_socket.clone());
            let sandbox_norm =
                normalize_abs_path(&sandbox_socket).unwrap_or(sandbox_socket.clone());
            if allow.contains(&host_norm) || allow.contains(&sandbox_norm) {
                continue;
            }
            if socket_covered_by_later_mount(profile, bind.idx, &sandbox_norm) {
                continue;
            }
            return Err(SandboxError::BackendValidation(format!(
                "unallowlisted Unix socket `{}` found inside mounted tree `{}` (sandbox path \
                 `{}`); host-socket masking is enabled. Allowlist the exact socket, add a later \
                 Tmpfs over its parent directory, or add a MaskFile over the socket destination",
                host_socket.display(),
                bind.src.display(),
                sandbox_norm.display()
            )));
        }
    }
    Ok(())
}

/// Whether the socket at `sandbox_socket` (as it would appear through the bind
/// at `bind_idx`) is hidden by a mount emitted LATER in the same stream: a
/// Tmpfs whose normalized destination equals the socket path or one of its
/// ancestor directories, or a MaskFile whose destination is exactly the socket
/// path (the empty file bind stacks over the socket node).
fn socket_covered_by_later_mount(
    profile: &SandboxProfile,
    bind_idx: usize,
    sandbox_socket: &Path,
) -> bool {
    for (idx, mount) in profile.mounts.iter().enumerate() {
        if idx <= bind_idx {
            continue;
        }
        match mount {
            MountSpec::Tmpfs { dst, .. } => {
                if let Ok(shield) = normalize_abs_path(dst)
                    && (sandbox_socket == shield || sandbox_socket.starts_with(&shield))
                {
                    return true;
                }
            }
            MountSpec::MaskFile { dst, .. } => {
                if let Ok(mask_dst) = normalize_abs_path(dst)
                    && mask_dst == sandbox_socket
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Recursively walk `root` with an explicit stack (never following symlink
/// directories) and return the host paths of every Unix domain socket inode.
///
/// Directory entry types come from [`std::fs::DirEntry::file_type`] (the
/// `d_type` of the directory entry). A symlink is never descended; when
/// following it with `std::fs::metadata` reveals a socket target, the link
/// path itself is reported. A missing root or a missing subdirectory is
/// skipped (a bind source that does not exist yet carries no sockets; bwrap
/// itself enforces source existence for strict binds). `PermissionDenied` is
/// tolerated only when `tolerate_permission_denied` is set (the `/etc`
/// defensive audit); every other read error fails closed.
fn audit_tree_sockets(
    root: &Path,
    tolerate_permission_denied: bool,
) -> Result<Vec<PathBuf>, SandboxError> {
    let mut found = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = match std::fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && tolerate_permission_denied =>
            {
                continue;
            }
            Err(error) => {
                return Err(SandboxError::InvalidPath {
                    path: current.to_string_lossy().into_owned(),
                    reason: format!("cannot audit mounted tree for Unix sockets: {error}"),
                });
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| SandboxError::InvalidPath {
                path: current.to_string_lossy().into_owned(),
                reason: format!("cannot read a directory entry while auditing sockets: {error}"),
            })?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| SandboxError::InvalidPath {
                    path: path.to_string_lossy().into_owned(),
                    reason: format!(
                        "cannot stat a directory entry while auditing sockets: {error}"
                    ),
                })?;
            if file_type_is_socket(file_type) {
                found.push(path);
                continue;
            }
            if file_type.is_symlink() {
                // Best-effort detection of a symlink to a socket; never descend.
                if let Ok(metadata) = std::fs::metadata(&path)
                    && file_type_is_socket(metadata.file_type())
                {
                    found.push(path);
                }
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(found)
}

/// Whether a filesystem type is a Unix domain socket (false on non-Unix).
#[cfg(unix)]
fn file_type_is_socket(file_type: std::fs::FileType) -> bool {
    use std::os::unix::fs::FileTypeExt;
    file_type.is_socket()
}

/// Whether a filesystem type is a Unix domain socket (false on non-Unix).
#[cfg(not(unix))]
fn file_type_is_socket(_file_type: std::fs::FileType) -> bool {
    false
}

/// Append the isolation flags this planner actually enforces, as native args.
fn append_isolation_args(profile: &SandboxProfile, args: &mut Vec<OsString>) {
    if profile.isolation.die_with_parent {
        args.push(OsString::from("--die-with-parent"));
    }
    if profile.isolation.unshare_pid {
        args.push(OsString::from("--unshare-pid"));
    }
    if profile.isolation.new_session {
        // `bwrap --new-session` calls setsid(2) and detaches the sandbox from
        // the controlling terminal, blocking the legacy TIOCSTI terminal
        // injection ioctl. Gate presets enable it; the interactive Herdr
        // engine view opts out to preserve foreground process-group parity.
        args.push(OsString::from("--new-session"));
    }
    match profile.isolation.network {
        NetworkPolicy::LoopbackOnly | NetworkPolicy::HostLoopbackRelayOnly => {
            args.push(OsString::from("--unshare-net"));
        }
        NetworkPolicy::Inherited => {}
    }
    if let crate::isolation::UserNamespacePolicy::UnprivilegedMap {
        inside_uid,
        inside_gid,
    } = profile.isolation.userns
    {
        args.extend([
            OsString::from("--unshare-user"),
            OsString::from("--uid"),
            OsString::from(inside_uid.to_string()),
            OsString::from("--gid"),
            OsString::from(inside_gid.to_string()),
        ]);
    }
}

/// Wrap a native bwrap argv stream in `systemd-run --user --scope` when a
/// cgroup plan is active.
fn wrap_with_systemd(
    backend: &BwrapBackend,
    cgroup: Option<&crate::limits::CgroupV2Plan>,
    bwrap_args: Vec<OsString>,
) -> (PathBuf, Vec<OsString>) {
    if let Some(cg) = cgroup {
        let mut wrapped = vec![
            OsString::from("--user"),
            OsString::from("--scope"),
            OsString::from("--unit"),
            OsString::from(cg.scope_name.clone()),
        ];
        if let Some(slice) = &cg.slice {
            wrapped.push(OsString::from(format!("--slice={slice}")));
        }
        for (k, v) in &cg.properties {
            // Always use the long `--property=KEY=VAL` form; the short `-p=`
            // spelling is accepted by systemd-run but is inconsistent and
            // was the source of a contract assertion mismatch.
            wrapped.push(OsString::from(format!("--property={k}={v}")));
        }
        wrapped.push(OsString::from("--"));
        wrapped.push(backend.bwrap_program.as_os_str().to_owned());
        wrapped.extend(bwrap_args);
        (backend.systemd_run_program.clone(), wrapped)
    } else {
        (backend.bwrap_program.clone(), bwrap_args)
    }
}
