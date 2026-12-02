//! Bubblewrap (`bwrap`) backend planner with optional `systemd-run` cgroup v2 wrapper.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::backend::{ExecutionPlan, SandboxBackend, SandboxError};
use crate::isolation::{NetworkPolicy, SeccompProfile, UserNamespacePolicy};
use crate::profile::{MountSpec, SandboxProfile, validate_abs_path};

/// Bubblewrap (`bwrap`) backend unifying `engine_view`, `sandbox.sh`, and `gate.sh`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BwrapBackend {
    /// Path to `bwrap` executable.
    pub bwrap_program: PathBuf,
    /// Optional path to `systemd-run` when cgroup v2 limits or delegation are active.
    pub systemd_run_program: PathBuf,
}

impl Default for BwrapBackend {
    fn default() -> Self {
        Self {
            bwrap_program: PathBuf::from("bwrap"),
            systemd_run_program: PathBuf::from("systemd-run"),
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
        let workdir_str = validate_abs_path(&profile.workdir)?;
        profile.env.validate()?;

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
        bwrap_args.extend(["--chdir".to_string(), workdir_str]);
        bwrap_args.push("--".to_string());
        bwrap_args.extend(profile.command.iter().cloned());

        let cgroup = profile.limits.compile_cgroup_plan(&profile.name)?;
        let notes = collect_plan_notes(profile);
        let (program, argv) = wrap_with_systemd(self, cgroup.as_ref(), bwrap_args);

        Ok(ExecutionPlan {
            program,
            argv,
            env: BTreeMap::new(),
            workdir: profile.workdir.clone(),
            cgroup,
            notes,
        })
    }
}

/// Validate and serialize `mounts` into bubblewrap CLI flag pairs.
pub fn emit_mount_args(
    mounts: &[MountSpec],
    bwrap_args: &mut Vec<String>,
) -> Result<(), SandboxError> {
    for mount in mounts {
        match mount {
            MountSpec::RoBind { src, dst } => {
                let s = validate_abs_path(src)?;
                let d = validate_abs_path(dst)?;
                bwrap_args.extend(["--ro-bind".to_string(), s, d]);
            }
            MountSpec::RoBindTry { src, dst } => {
                let s = validate_abs_path(src)?;
                let d = validate_abs_path(dst)?;
                bwrap_args.extend(["--ro-bind-try".to_string(), s, d]);
            }
            MountSpec::RwBind { src, dst } => {
                let s = validate_abs_path(src)?;
                let d = validate_abs_path(dst)?;
                if d == "/" {
                    return Err(SandboxError::InvalidPath {
                        path: d,
                        reason: "refusing writable mount of `/` root".to_string(),
                    });
                }
                bwrap_args.extend(["--bind".to_string(), s, d]);
            }
            MountSpec::Dir { dst } => {
                let d = validate_abs_path(dst)?;
                bwrap_args.extend(["--dir".to_string(), d]);
            }
            MountSpec::RemountRo { dst } => {
                let d = validate_abs_path(dst)?;
                bwrap_args.extend(["--remount-ro".to_string(), d]);
            }
            MountSpec::Tmpfs { dst, size_bytes } => {
                let d = validate_abs_path(dst)?;
                if let Some(sz) = size_bytes {
                    bwrap_args.extend(["--size".to_string(), sz.to_string()]);
                }
                bwrap_args.extend(["--tmpfs".to_string(), d]);
            }
            MountSpec::MaskFile { empty_file, dst } => {
                let empty = validate_abs_path(empty_file)?;
                let d = validate_abs_path(dst)?;
                if empty == "/dev/null" {
                    return Err(SandboxError::InvalidPath {
                        path: empty,
                        reason: "MaskFile must use a 0444 empty regular file, never /dev/null"
                            .to_string(),
                    });
                }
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
                let l = validate_abs_path(link)?;
                bwrap_args.extend(["--symlink".to_string(), target.clone(), l]);
            }
        }
    }
    Ok(())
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
    if let UserNamespacePolicy::UnprivilegedMap {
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

fn collect_plan_notes(profile: &SandboxProfile) -> Vec<String> {
    let mut notes = Vec::new();
    if profile.isolation.landlock.enabled {
        notes.push(format!(
            "landlock: {} rule(s) configured",
            profile.isolation.landlock.rules.len()
        ));
    }
    if profile.isolation.seccomp != SeccompProfile::Disabled {
        notes.push(format!(
            "seccomp: {} syscalls blocked",
            profile.isolation.seccomp.denied_syscalls().len()
        ));
    }
    if profile.isolation.socket_mask.mask_host_sockets {
        notes.push(format!(
            "socket_mask: active ({} allowed socket(s))",
            profile.isolation.socket_mask.allow_sockets.len()
        ));
    }
    notes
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
        for (k, v) in &cg.properties {
            wrapped.push(format!("-p={k}={v}"));
        }
        wrapped.push("--".to_string());
        wrapped.push(backend.bwrap_program.display().to_string());
        wrapped.extend(bwrap_args);
        (backend.systemd_run_program.clone(), wrapped)
    } else {
        (backend.bwrap_program.clone(), bwrap_args)
    }
}
