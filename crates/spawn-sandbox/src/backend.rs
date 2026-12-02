//! Sandbox backend abstraction, execution plans, and typed validation errors.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;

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
    pub env: BTreeMap<String, String>,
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
}

impl ExecutionPlan {
    /// Re-validate every [`PinnedMount`] recorded in this plan.
    ///
    /// For each pin this re-runs the full trusted ancestor-chain check,
    /// re-stats the source with `symlink_metadata`, confirms the expected
    /// file type and mask contract (empty `0o444` regular file for
    /// [`PinnedMountKind::MaskFile`]; Unix socket for
    /// [`PinnedMountKind::UnixSocket`]), and compares `(dev, ino, uid, mode)`
    /// against the identity captured at planning. Any inode replacement,
    /// permission change, symlink insertion, or untrusted ancestor fails
    /// closed with [`SandboxError`].
    pub fn verify_pinned_mounts(&self) -> Result<(), SandboxError> {
        for pin in &self.pinned_mounts {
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
                    if !metadata.file_type().is_file()
                        || metadata.len() != 0
                        || metadata.mode() & 0o777 != 0o444
                    {
                        return Err(SandboxError::InvalidPath {
                            path: pin.src.to_string_lossy().into_owned(),
                            reason:
                                "pinned MaskFile source is no longer an empty 0o444 regular file"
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
                                reason:
                                    "pinned UnixSocket source is no longer a Unix domain socket"
                                        .to_string(),
                            });
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = metadata;
                        return Err(SandboxError::UnsupportedOnHost(
                            "Unix socket pin verification is only supported on Unix hosts"
                                .to_string(),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Build the [`std::process::Command`] that executes this plan.
    ///
    /// Runs [`ExecutionPlan::verify_pinned_mounts`] first so a swapped or
    /// tampered pinned source aborts before any process is spawned; the
    /// command then uses the native [`OsString`] argv with a cleared
    /// environment and the plan's cleaned env map.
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
