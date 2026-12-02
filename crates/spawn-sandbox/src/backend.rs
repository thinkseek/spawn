//! Sandbox backend abstraction, execution plans, and typed validation errors.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use thiserror::Error;

use crate::limits::CgroupV2Plan;
use crate::profile::SandboxProfile;

/// Errors returned while validating or planning a sandboxed execution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SandboxError {
    /// A mount or working directory path is invalid (relative, empty, or contains NUL).
    #[error("invalid sandbox path `{path}`: {reason}")]
    InvalidPath {
        /// Offending path string.
        path: String,
        /// Explanation.
        reason: String,
    },
    /// A forbidden credential or database URL environment variable would enter the sandbox.
    #[error("forbidden environment variable `{key}` blocked from entering sandbox")]
    SecretEnvLeak {
        /// Offending variable name.
        key: String,
    },
    /// Sandbox profile lacked an explicit writable working tree or target root.
    #[error("sandbox profile requires at least one writable workspace/tmp mount")]
    MissingWritableRoot,
    /// Resource limits or cgroup v2 parameters failed validation.
    #[error("invalid resource limits: {0}")]
    InvalidLimits(String),
    /// Requested isolation or backend feature is unsupported on this host.
    #[error("sandbox backend unsupported on host: {0}")]
    UnsupportedOnHost(String),
    /// Backend-specific validation error.
    #[error("sandbox backend validation error: {0}")]
    BackendValidation(String),
}

/// Kind of a host path whose inode identity is pinned into an [`ExecutionPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinnedMountKind {
    /// A private empty `0o444` regular file bound over a secret file
    /// (`MountSpec::MaskFile`).
    MaskFile,
    /// A trusted host Unix-domain socket bound read-only into the sandbox
    /// (`MountSpec::UnixSocketBind`, e.g. the gate PostgreSQL socket).
    UnixSocket,
}

/// A mount source validated at plan time and pinned by its kernel identity
/// (`st_dev`, `st_ino`, `st_uid`, `st_mode`).
///
/// [`ExecutionPlan::verify_pinned_mounts`] re-stats every pinned source and
/// re-runs the trusted-ancestor-chain and file-type checks before the plan is
/// executed, so an inode swap (rename/replace) between planning and launch is
/// detected and fails closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMount {
    /// Whether the pinned source is a mask file or a Unix socket.
    pub kind: PinnedMountKind,
    /// Host source path as validated and normalized at plan time.
    pub src: PathBuf,
    /// Destination path inside the sandbox.
    pub dst: PathBuf,
    /// `st_dev` of the source inode.
    pub dev: u64,
    /// `st_ino` of the source inode.
    pub ino: u64,
    /// `st_uid` of the source inode.
    pub uid: u32,
    /// `st_mode` of the source inode (full mode bits).
    pub mode: u32,
}

/// Classification of a generic bind source captured while planning an
/// [`ExecutionPlan`] (Codex R5 P1-4).
///
/// The launch re-verification in [`ExecutionPlan::verify_pinned_mounts`]
/// dispatches on this kind so that missing sources, plain files, real
/// directories, and symlinks-to-directories are each re-checked with the
/// matching `stat`/`read_link`/rescan contract instead of assuming every
/// audited source is a directory. The identity fields duplicate the
/// top-level [`AuditedDir::dev`]/[`AuditedDir::ino`] for self-contained
/// serialized records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditedSourceKind {
    /// The source path did not exist at plan time (typically a
    /// `RoBindTry`); launch verification requires it to still be absent.
    Missing,
    /// A non-symlink regular file (or a bind whose followed source is a
    /// regular file) with its pinned kernel identity.
    RegularFile {
        /// `st_dev` of the file inode.
        dev: u64,
        /// `st_ino` of the file inode.
        ino: u64,
    },
    /// A real, non-symlink directory with its pinned kernel identity.
    Directory {
        /// `st_dev` of the directory inode.
        dev: u64,
        /// `st_ino` of the directory inode.
        ino: u64,
    },
    /// A symlink pointing at a directory.
    ///
    /// `link_target` is the exact `read_link` spelling recorded at plan
    /// time; `target_dev`/`target_ino` are the FOLLOWED target directory
    /// identity.
    SymlinkToDir {
        /// Raw symlink target string as returned by `read_link`.
        link_target: PathBuf,
        /// `st_dev` of the followed target directory.
        target_dev: u64,
        /// `st_ino` of the followed target directory.
        target_ino: u64,
    },
}

impl Default for AuditedSourceKind {
    /// Older serialized records (pre-R5) only described directory trees;
    /// their identity lives in the top-level [`AuditedDir::dev`]/[`AuditedDir::ino`].
    fn default() -> Self {
        Self::Directory { dev: 0, ino: 0 }
    }
}

/// A mount tree whose directory identity and socket/credential contents were
/// audited while planning and are re-checked immediately before launch.
///
/// `BwrapBackend::plan` records one [`AuditedDir`] per non-exempt generic bind
/// source that participates in the socket-mask audit, including missing
/// sources, regular files, and symlinks-to-directories (Codex R5 P1-4).
/// [`ExecutionPlan::verify_pinned_mounts`] re-checks the source according to
/// [`AuditedSourceKind`] and re-runs the credential/socket scans so a
/// credential planted or a socket created after planning aborts the launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditedDir {
    /// Host source path as normalized at plan time.
    pub src: PathBuf,
    /// Destination path inside the sandbox.
    pub dst: PathBuf,
    /// Source classification at plan time (defaults to
    /// [`AuditedSourceKind::Directory`] for records serialized before R5).
    #[serde(default)]
    pub kind: AuditedSourceKind,
    /// `st_dev` of the verified source inode at plan time.
    ///
    /// For [`AuditedSourceKind::SymlinkToDir`] this is the followed target
    /// directory's device; for [`AuditedSourceKind::Missing`] it is zero.
    pub dev: u64,
    /// `st_ino` of the verified source inode at plan time.
    ///
    /// For [`AuditedSourceKind::SymlinkToDir`] this is the followed target
    /// directory's inode; for [`AuditedSourceKind::Missing`] it is zero.
    pub ino: u64,
    /// Whether this tree belongs to a `GateBuild`/`GateScenario` profile
    /// (enables the recursive credential re-scan at launch).
    pub is_gate: bool,
    /// Socket paths discovered inside the tree at plan time (kernel identity
    /// is not pinned for these; any NEW socket at launch is rejected).
    #[serde(default)]
    pub known_sockets: Vec<PathBuf>,
    /// Normalized destinations of earlier `Tmpfs` mounts that shield runtime
    /// credential roots for this bind, used to rebuild the protected-root
    /// set during the launch credential re-scan (Codex R5 P1-4).
    #[serde(default)]
    pub shield_roots: Vec<PathBuf>,
    /// Canonicalized approved bind root used to allow internal symlinks whose
    /// resolved targets stay inside the approved tree while still rejecting
    /// escapes into protected roots (Codex R5 P2-4).
    #[serde(default)]
    pub approved_root: Option<PathBuf>,
}

/// Deterministic, shell-free execution plan produced by a [`SandboxBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlan {
    /// Top-level launcher executable (e.g., `/usr/bin/bwrap` or `systemd-run`).
    pub program: PathBuf,
    /// Ordered argument list passed directly to `execve`.
    ///
    /// Native [`OsString`] storage so non-UTF-8 paths (for example a mask
    /// source or workspace containing arbitrary bytes) survive planning and
    /// reach `Command::arg` without a `to_string_lossy()` round-trip that
    /// would corrupt the path.
    pub argv: Vec<OsString>,
    /// Cleaned environment handed to the top-level launcher.
    ///
    /// Values are native [`OsString`] so non-UTF-8 values (raw byte paths in
    /// `TMPDIR`/`RUSTUP_HOME`, ...) survive to `execve`; keys remain strict
    /// UTF-8 environment variable names.
    pub env: BTreeMap<String, OsString>,
    /// Working directory inside the sandbox (`None` => backend default, no `--chdir`).
    pub workdir: Option<PathBuf>,
    /// Optional cgroup v2 enforcement / delegation metadata.
    pub cgroup: Option<CgroupV2Plan>,
    /// Non-fatal planning notes (e.g., seccomp / Landlock rules attached).
    pub notes: Vec<String>,
    /// Identity-pinned mask files and Unix sockets validated at plan time.
    ///
    /// Defaults to empty for plans that carry no pinned sources; older
    /// serialized plans deserialize without this field.
    #[serde(default)]
    pub pinned_mounts: Vec<PinnedMount>,
    /// Directory trees audited for sockets/credentials at plan time and
    /// re-verified before launch.
    #[serde(default)]
    pub audited_dirs: Vec<AuditedDir>,
}

/// A launch-ready command together with the open read-only file descriptors
/// backing every pinned [`PinnedMountKind::MaskFile`].
///
/// The [`std::fs::File`] handles are kept alive for the lifetime of the
/// [`PreparedLaunch`]; callers spawn the command while the value is in scope
/// so the pinned mask inodes cannot be replaced behind the open descriptors.
#[derive(Debug)]
pub struct PreparedLaunch {
    /// The verified command (cleared environment, native OsString argv).
    pub command: std::process::Command,
    /// Open read-only FDs for the pinned empty mask files.
    pinned_files: Vec<std::fs::File>,
}

impl PreparedLaunch {
    /// Consume the prepared launch and return the command plus the pinned FDs.
    ///
    /// The FDs must remain open until the child has been spawned; typical use
    /// is `let mut prepared = plan.prepare_launch()?; let child = prepared.command.spawn()?;`
    /// with `prepared` kept alive across the spawn call.
    pub fn into_parts(self) -> (std::process::Command, Vec<std::fs::File>) {
        (self.command, self.pinned_files)
    }
}

/// Re-validate every [`PinnedMount`] in `pins`.
///
/// Extracted as a free function so host-side plan wrappers that carry their
/// own pinned list (the spawn-host engine-view `Plan`/`NativePlan`) can run
/// the identical identity and file-type verification without constructing an
/// [`ExecutionPlan`].
pub fn verify_pinned_mounts_list(pins: &[PinnedMount]) -> Result<(), SandboxError> {
    for pin in pins {
        let metadata =
            std::fs::symlink_metadata(&pin.src).map_err(|error| SandboxError::InvalidPath {
                path: pin.src.to_string_lossy().into_owned(),
                reason: format!("pinned mount source cannot be stat'd: {error}"),
            })?;
        crate::profile::validate_trusted_ancestor_chain(&pin.src, &metadata)?;
        #[cfg(unix)]
        {
            if metadata.dev() != pin.dev
                || metadata.ino() != pin.ino
                || metadata.uid() != pin.uid
                || metadata.mode() != pin.mode
            {
                return Err(SandboxError::BackendValidation(format!(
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
                    return Err(SandboxError::InvalidPath {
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
                        return Err(SandboxError::InvalidPath {
                            path: pin.src.to_string_lossy().into_owned(),
                            reason: "pinned UnixSocket source is no longer a Unix domain socket"
                                .to_string(),
                        });
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = metadata;
                    return Err(SandboxError::UnsupportedOnHost(
                        "Unix socket pin verification is only supported on Unix hosts".to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Open a pinned MaskFile source with `O_RDONLY|O_NOFOLLOW` and re-verify the
/// open descriptor against the pinned identity and the empty `0o444` contract
/// (Codex R5 P1-1).
///
/// The returned [`std::fs::File`] owns the descriptor; its `CLOEXEC` flag is
/// cleared by the caller so the number can be passed to bwrap via
/// `--ro-bind-data`.
#[cfg(unix)]
fn open_pinned_mask_fd(pin: &PinnedMount) -> Result<std::fs::File, SandboxError> {
    use rustix::fs::{Mode, OFlags};
    use std::os::unix::fs::MetadataExt;

    let owned = rustix::fs::open(&pin.src, OFlags::RDONLY | OFlags::NOFOLLOW, Mode::empty())
        .map_err(|error| SandboxError::InvalidPath {
            path: pin.src.to_string_lossy().into_owned(),
            reason: format!("pinned MaskFile source cannot be opened with O_NOFOLLOW: {error}"),
        })?;
    let file = std::fs::File::from(owned);
    let fd_meta = file.metadata().map_err(|error| {
        SandboxError::BackendValidation(format!(
            "fstat of pinned mask file `{}` failed: {error}",
            pin.src.display()
        ))
    })?;
    if fd_meta.dev() != pin.dev
        || fd_meta.ino() != pin.ino
        || fd_meta.uid() != pin.uid
        || fd_meta.mode() & 0o7777 != 0o444
        || fd_meta.len() != 0
    {
        return Err(SandboxError::BackendValidation(format!(
            "open mask file `{}` identity/contract mismatch after open \
             (planned dev={} ino={} uid={} mode={:04o}; fd dev={} ino={} uid={} \
             mode={:04o} len={}); refusing to launch",
            pin.src.display(),
            pin.dev,
            pin.ino,
            pin.uid,
            pin.mode & 0o7777,
            fd_meta.dev(),
            fd_meta.ino(),
            fd_meta.uid(),
            fd_meta.mode() & 0o7777,
            fd_meta.len(),
        )));
    }
    let lstat = std::fs::symlink_metadata(&pin.src).map_err(|error| SandboxError::InvalidPath {
        path: pin.src.to_string_lossy().into_owned(),
        reason: format!("pinned MaskFile source cannot be lstat'd after open: {error}"),
    })?;
    if lstat.file_type().is_symlink() || lstat.dev() != pin.dev || lstat.ino() != pin.ino {
        return Err(SandboxError::BackendValidation(format!(
            "pinned mask path `{}` became a symlink or changed inode while opening; \
             refusing to launch",
            pin.src.display()
        )));
    }
    Ok(file)
}

/// Rewrite one MaskFile path-bind argv triple into the descriptor-passing
/// five-token form (Codex R5 P1-1).
///
/// The exact `(src, dst)` pair is matched as a contiguous
/// `--ro-bind <src> <dst>` window; the window is replaced with
/// `--perms 0444 --ro-bind-data <fd> <dst>`. Matching by the full pair (rather
/// than by source alone) lets two pins that share a source but bind to
/// distinct destinations each rewrite their own slot with their own FD.
#[cfg(unix)]
fn rewrite_mask_slot_to_fd(
    argv: &mut Vec<OsString>,
    src: &Path,
    dst: &Path,
    raw_fd: i32,
) -> Result<(), SandboxError> {
    let src_os: &OsStr = src.as_os_str();
    let dst_os: &OsStr = dst.as_os_str();
    let position = argv.windows(3).position(|window| {
        window[0] == OsStr::new("--ro-bind")
            && window[1].as_os_str() == src_os
            && window[2].as_os_str() == dst_os
    });
    let Some(index) = position else {
        return Err(SandboxError::BackendValidation(format!(
            "cannot locate the planned `--ro-bind` slot for mask `{}` -> `{}` in argv; \
             the descriptor-pinned launch requires the original path triple",
            src.display(),
            dst.display()
        )));
    };
    argv.splice(
        index..index + 3,
        [
            OsString::from("--perms"),
            OsString::from("0444"),
            OsString::from("--ro-bind-data"),
            OsString::from(raw_fd.to_string()),
            dst.as_os_str().to_owned(),
        ],
    );
    Ok(())
}

impl ExecutionPlan {
    /// Re-validate every [`PinnedMount`] and every [`AuditedDir`] recorded in
    /// this plan.
    ///
    /// For each pin this re-runs the full trusted ancestor-chain check,
    /// re-stats the source with `symlink_metadata`, confirms the expected
    /// file type and mask contract (empty `0o444` regular file for
    /// [`PinnedMountKind::MaskFile`]; Unix socket for
    /// [`PinnedMountKind::UnixSocket`]), and compares `(dev, ino, uid, mode)`
    /// against the identity captured at planning. Any inode replacement,
    /// permission change, symlink insertion, or untrusted ancestor fails
    /// closed with [`SandboxError`]. Each audited directory is re-statted and
    /// re-scanned for credentials and newly appeared sockets.
    pub fn verify_pinned_mounts(&self) -> Result<(), SandboxError> {
        verify_pinned_mounts_list(&self.pinned_mounts)?;
        for dir in &self.audited_dirs {
            crate::bwrap::verify_audited_dir(dir)?;
        }
        Ok(())
    }

    /// Verify the plan and build a [`PreparedLaunch`].
    ///
    /// In addition to [`ExecutionPlan::verify_pinned_mounts`], every
    /// [`PinnedMountKind::MaskFile`] source is opened with `O_RDONLY|O_NOFOLLOW`
    /// via rustix and the open file descriptor is fstat'd to confirm the
    /// pinned identity and the `0o444` empty-file contract; a final
    /// `symlink_metadata` confirms the path itself is still a non-symlink.
    ///
    /// Codex R5 P1-1: the descriptor's `FD_CLOEXEC` flag is cleared and the
    /// matching argv slot is rewritten from the path bind triple
    /// `--ro-bind <src> <dst>` to the descriptor-passing form
    /// `--perms 0444 --ro-bind-data <fd> <dst>`. Each mask pin gets its own
    /// [`std::fs::File`]/descriptor (two pins sharing one source but targeting
    /// distinct destinations are matched by their exact `(src, dst)` slot
    /// pair). The pinned descriptors have `CLOEXEC` cleared so the kernel
    /// keeps them open across `execve`; all other Rust-owned descriptors keep
    /// `CLOEXEC` and are closed at exec. (The pinned Rust 1.95 toolchain
    /// removed `CommandExt::close_fds`; the default spawn path preserves the
    /// pin, as proven by the R5 real-bwrap integration test.) The open mask
    /// FDs are carried in the [`PreparedLaunch`] and stay alive until the
    /// caller drops it, so unlinking or replacing the host mask path after
    /// this call cannot change what bwrap mounts.
    ///
    /// The returned command uses the native [`OsString`] argv with a cleared
    /// environment and the plan's cleaned env map.
    pub fn prepare_launch(&self) -> Result<PreparedLaunch, SandboxError> {
        self.verify_pinned_mounts()?;
        let mut pinned_files = Vec::with_capacity(self.pinned_mounts.len());
        // Unix descriptor-pinning tokens: (slot source, slot destination, raw
        // FD number embedded in the rewritten argv).
        #[cfg(unix)]
        let mut fd_slots: Vec<(PathBuf, PathBuf, i32)> = Vec::new();
        for pin in &self.pinned_mounts {
            if pin.kind != PinnedMountKind::MaskFile {
                continue;
            }
            #[cfg(unix)]
            {
                let file = open_pinned_mask_fd(pin)?;
                let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&file);
                // Clear CLOEXEC so the descriptor reaches bwrap across execve;
                // the raw number is referenced by the rewritten argv slot.
                rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty()).map_err(|error| {
                    SandboxError::BackendValidation(format!(
                        "clear CLOEXEC on pinned mask `{}` failed: {error}",
                        pin.src.display()
                    ))
                })?;
                fd_slots.push((pin.src.clone(), pin.dst.clone(), raw_fd));
                pinned_files.push(file);
            }
            #[cfg(not(unix))]
            {
                let file =
                    std::fs::File::open(&pin.src).map_err(|error| SandboxError::InvalidPath {
                        path: pin.src.to_string_lossy().into_owned(),
                        reason: format!(
                            "pinned MaskFile source cannot be opened read-only: {error}"
                        ),
                    })?;
                pinned_files.push(file);
            }
        }
        let mut argv = self.argv.clone();
        #[cfg(unix)]
        for (src, dst, raw_fd) in &fd_slots {
            rewrite_mask_slot_to_fd(&mut argv, src, dst, *raw_fd)?;
        }
        let mut command = std::process::Command::new(&self.program);
        command.args(&argv);
        command.env_clear();
        command.envs(&self.env);
        // The mask descriptors have CLOEXEC cleared and their numbers are
        // embedded in argv; the kernel keeps them open across execve and
        // bwrap consumes them via `--ro-bind-data`. Rust 1.95 removed
        // `CommandExt::close_fds`; the default spawn path preserves
        // non-CLOEXEC descriptors (proven by the R5 real-bwrap pin test).
        Ok(PreparedLaunch {
            command,
            pinned_files,
        })
    }

    /// Build the [`std::process::Command`] that executes this plan.
    ///
    /// Runs [`ExecutionPlan::verify_pinned_mounts`] first so a swapped or
    /// tampered pinned source aborts before any process is spawned; the
    /// command then uses the native [`OsString`] argv with a cleared
    /// environment and the plan's cleaned env map.
    ///
    /// Callers that want the open mask-file descriptors pinned across spawn
    /// should use [`ExecutionPlan::prepare_launch`] instead.
    pub fn build_command(&self) -> Result<std::process::Command, SandboxError> {
        self.verify_pinned_mounts()?;
        let mut command = std::process::Command::new(&self.program);
        command.args(&self.argv);
        command.env_clear();
        command.envs(&self.env);
        Ok(command)
    }
}

/// Pluggable isolation backend compiler.
pub trait SandboxBackend {
    /// Human-readable backend identifier (`"bwrap"`, `"firecracker"`, `"apple-vz"`).
    fn name(&self) -> &'static str;

    /// Validate `profile` and compile a deterministic [`ExecutionPlan`].
    fn plan(&self, profile: &SandboxProfile) -> Result<ExecutionPlan, SandboxError>;
}
