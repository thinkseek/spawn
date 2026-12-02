//! Bubblewrap (`bwrap`) backend planner with optional `systemd-run` cgroup v2 wrapper.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::backend::{ExecutionPlan, SandboxBackend, SandboxError};
use crate::isolation::{NetworkPolicy, SeccompProfile};
use crate::profile::{MountSpec, SandboxProfile, normalize_abs_path};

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
        let workdir = match &profile.workdir {
            Some(dir) => Some(normalize_abs_path(dir)?.to_string_lossy().into_owned()),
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

        let mut bwrap_args = Vec::new();
        emit_mount_args(&profile.mounts, &mut bwrap_args)?;
        append_isolation_args(profile, &mut bwrap_args);
        if profile.env.clear_env {
            bwrap_args.push("--clearenv".to_string());
        }
        for key in &profile.env.unset_vars {
            bwrap_args.extend(["--unsetenv".to_string(), key.clone()]);
        }
        for (key, val) in &profile.env.vars {
            bwrap_args.extend(["--setenv".to_string(), key.clone(), val.clone()]);
        }
        if let Some(dir) = &workdir {
            bwrap_args.extend(["--chdir".to_string(), dir.clone()]);
        }
        bwrap_args.push("--".to_string());
        bwrap_args.extend(profile.command.iter().cloned());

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
            // rejected by `ensure_isolation_supported`; there are no
            // notes-only enforcement claims.
            notes: Vec::new(),
        })
    }
}

/// Reject isolation requests that this planner cannot compile into real
/// bwrap enforcement.
///
/// The bwrap argv stream emitted here covers PID namespace, parent-death
/// signaling, user namespace mapping, and network namespace mode. Landlock
/// rules, seccomp-BPF profiles, host Unix-socket masking, and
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
    if isolation.socket_mask.mask_host_sockets {
        return Err(SandboxError::UnsupportedOnHost(
            "host socket masking is not compiled into the bwrap plan; express \
             each masked socket as an explicit Tmpfs/MaskFile mount or disable \
             `socket_mask.mask_host_sockets`"
                .to_string(),
        ));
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

/// Validate and serialize `mounts` into bubblewrap CLI flag pairs.
///
/// Every path is lexically normalized through
/// [`crate::profile::normalize_abs_path`] so equivalent spellings
/// (`//`, `/./`, `/foo//bar`) cannot bypass root checks. Writable binds onto
/// the normalized root `/` are refused, and [`MountSpec::MaskFile`] sources
/// must be real, empty, read-only regular files (never `/dev/null`, symlinks,
/// directories, or FIFOs).
pub fn emit_mount_args(
    mounts: &[MountSpec],
    bwrap_args: &mut Vec<String>,
) -> Result<(), SandboxError> {
    for mount in mounts {
        match mount {
            MountSpec::RoBind { src, dst } => {
                let s = normalize_abs_path(src)?.to_string_lossy().into_owned();
                let d = normalize_abs_path(dst)?.to_string_lossy().into_owned();
                bwrap_args.extend(["--ro-bind".to_string(), s, d]);
            }
            MountSpec::RoBindTry { src, dst } => {
                let s = normalize_abs_path(src)?.to_string_lossy().into_owned();
                let d = normalize_abs_path(dst)?.to_string_lossy().into_owned();
                bwrap_args.extend(["--ro-bind-try".to_string(), s, d]);
            }
            MountSpec::RwBind { src, dst } => {
                let s = normalize_abs_path(src)?.to_string_lossy().into_owned();
                let d = normalize_abs_path(dst)?;
                if d.as_os_str() == "/" {
                    return Err(SandboxError::InvalidPath {
                        path: "/".to_string(),
                        reason: "refusing writable mount of `/` root (normalized destination)"
                            .to_string(),
                    });
                }
                bwrap_args.extend(["--bind".to_string(), s, d.to_string_lossy().into_owned()]);
            }
            MountSpec::Dir { dst } => {
                let d = normalize_abs_path(dst)?.to_string_lossy().into_owned();
                bwrap_args.extend(["--dir".to_string(), d]);
            }
            MountSpec::RemountRo { dst } => {
                let d = normalize_abs_path(dst)?.to_string_lossy().into_owned();
                bwrap_args.extend(["--remount-ro".to_string(), d]);
            }
            MountSpec::Tmpfs { dst, size_bytes } => {
                let d = normalize_abs_path(dst)?.to_string_lossy().into_owned();
                if let Some(sz) = size_bytes {
                    bwrap_args.extend(["--size".to_string(), sz.to_string()]);
                }
                bwrap_args.extend(["--tmpfs".to_string(), d]);
            }
            MountSpec::MaskFile { empty_file, dst } => {
                let empty = validate_empty_mask_file(empty_file)?;
                let d = normalize_abs_path(dst)?.to_string_lossy().into_owned();
                bwrap_args.extend(["--ro-bind".to_string(), empty, d]);
            }
            MountSpec::Dev => {
                bwrap_args.extend(["--dev".to_string(), "/dev".to_string()]);
            }
            MountSpec::Proc => {
                bwrap_args.extend(["--proc".to_string(), "/proc".to_string()]);
            }
            MountSpec::Symlink { target, link } => {
                if target.contains('\0') {
                    return Err(SandboxError::InvalidPath {
                        path: target.clone(),
                        reason: "symlink target contains NUL".to_string(),
                    });
                }
                let l = normalize_abs_path(link)?.to_string_lossy().into_owned();
                bwrap_args.extend(["--symlink".to_string(), target.clone(), l]);
            }
        }
    }
    Ok(())
}

/// Validate the empty regular file used to shadow a secret file via
/// `--ro-bind empty_file dst`.
///
/// The file must:
/// - be an absolute lexical path (normalized, no `..`);
/// - not be `/dev/null` (which is a character device and would make the mask
///   silently read as EOF in a way that diverges from a real empty file);
/// - exist and be a regular file according to `symlink_metadata` (so symlinks,
///   directories, FIFOs, and devices are rejected without following links);
/// - have length zero;
/// - be non-writable by anyone (`mode & 0o222 == 0`; the canonical fixture is
///   mode `0o444`).
///
/// Returns the normalized path as a string for argv emission.
pub fn validate_empty_mask_file(empty_file: &Path) -> Result<String, SandboxError> {
    let normalized = normalize_abs_path(empty_file)?;
    let rendered = normalized.to_string_lossy().into_owned();
    if normalized.as_os_str() == "/" || rendered == "/dev/null" {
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
            reason: "mask empty file must be a regular file (symlinks, directories, FIFOs, \
                     and devices are rejected)"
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
        if metadata.mode() & 0o222 != 0 {
            return Err(SandboxError::InvalidPath {
                path: rendered,
                reason: format!(
                    "mask empty file must be read-only (mode 0o444, got {:04o}); \
                     writable mask files are rejected",
                    metadata.mode() & 0o7777
                ),
            });
        }
    }
    Ok(rendered)
}

fn append_isolation_args(profile: &SandboxProfile, bwrap_args: &mut Vec<String>) {
    if profile.isolation.die_with_parent {
        bwrap_args.push("--die-with-parent".to_string());
    }
    if profile.isolation.unshare_pid {
        bwrap_args.push("--unshare-pid".to_string());
    }
    match profile.isolation.network {
        NetworkPolicy::LoopbackOnly | NetworkPolicy::HostLoopbackRelayOnly => {
            bwrap_args.push("--unshare-net".to_string());
        }
        NetworkPolicy::Inherited => {}
    }
    if let crate::isolation::UserNamespacePolicy::UnprivilegedMap {
        inside_uid,
        inside_gid,
    } = profile.isolation.userns
    {
        bwrap_args.extend([
            "--unshare-user".to_string(),
            "--uid".to_string(),
            inside_uid.to_string(),
            "--gid".to_string(),
            inside_gid.to_string(),
        ]);
    }
}

fn wrap_with_systemd(
    backend: &BwrapBackend,
    cgroup: Option<&crate::limits::CgroupV2Plan>,
    bwrap_args: Vec<String>,
) -> (PathBuf, Vec<String>) {
    if let Some(cg) = cgroup {
        let mut wrapped = vec![
            "--user".to_string(),
            "--scope".to_string(),
            "--unit".to_string(),
            cg.scope_name.clone(),
        ];
        if let Some(slice) = &cg.slice {
            wrapped.push(format!("--slice={slice}"));
        }
        for (k, v) in &cg.properties {
            // Always use the long `--property=KEY=VAL` form; the short `-p=`
            // spelling is accepted by systemd-run but is inconsistent and
            // was the source of a contract assertion mismatch.
            wrapped.push(format!("--property={k}={v}"));
        }
        wrapped.push("--".to_string());
        wrapped.push(backend.bwrap_program.display().to_string());
        wrapped.extend(bwrap_args);
        (backend.systemd_run_program.clone(), wrapped)
    } else {
        (backend.bwrap_program.clone(), bwrap_args)
    }
}
