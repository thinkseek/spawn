//! MicroVM backend contract for Firecracker (Linux) and Virtualization.framework (macOS).

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::backend::{ExecutionPlan, SandboxBackend, SandboxError};
use crate::isolation::NetworkPolicy;
use crate::profile::{SandboxProfile, validate_abs_path};

/// Supported hypervisor engines for [`MicroVmBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmHypervisor {
    /// Linux KVM Firecracker microVM.
    Firecracker,
    /// macOS Apple Virtualization.framework runner.
    AppleVirtualization,
}

/// Rootfs copy-on-write snapshot mode inside a microVM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RootfsMode {
    /// Read-only base rootfs paired with an ephemeral CoW overlay disk.
    #[default]
    ReadOnlyWithCowOverlay,
    /// Restore directly from a pre-warmed memory/disk microVM snapshot.
    SnapshotRestore,
}

/// Configuration for [`MicroVmBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicroVmConfig {
    /// Hypervisor kind.
    pub hypervisor: VmHypervisor,
    /// Path to hypervisor launcher binary.
    pub launcher: PathBuf,
    /// Path to uncompressed/compressed guest Linux kernel image.
    pub kernel_image: PathBuf,
    /// Path to base read-only rootfs image.
    pub rootfs_image: PathBuf,
    /// Optional microVM snapshot directory when `rootfs_mode == SnapshotRestore`.
    pub snapshot_dir: Option<PathBuf>,
    /// Rootfs mode.
    pub rootfs_mode: RootfsMode,
    /// Guest vCPU count.
    pub vcpus: u8,
    /// Guest RAM allocation in MiB.
    pub mem_mib: u32,
    /// Guest vsock CID (>= 3).
    pub vsock_cid: u32,
}

/// MicroVM backend planning Firecracker or Apple Virtualization.framework launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicroVmBackend {
    /// Hypervisor and guest image configuration.
    pub config: MicroVmConfig,
}

impl MicroVmBackend {
    /// Render the Firecracker machine/drive/boot configuration JSON payload.
    pub fn firecracker_machine_config(
        &self,
        profile: &SandboxProfile,
    ) -> Result<serde_json::Value, SandboxError> {
        self.validate_config()?;
        profile.env.validate()?;
        let _ = validate_abs_path(&profile.workdir)?;
        let boot_args = format!(
            "console=ttyS0 reboot=k panic=1 pci=off init=/sbin/spawn-vm-init spawn.net={}",
            match profile.isolation.network {
                NetworkPolicy::LoopbackOnly => "none",
                NetworkPolicy::HostLoopbackRelayOnly => "vsock-relay",
                NetworkPolicy::Inherited => "tap",
            }
        );
        Ok(serde_json::json!({
            "boot-source": {
                "kernel_image_path": self.config.kernel_image,
                "boot_args": boot_args,
            },
            "drives": [
                {
                    "drive_id": "rootfs",
                    "path_on_host": self.config.rootfs_image,
                    "is_root_device": true,
                    "is_read_only": self.config.rootfs_mode == RootfsMode::ReadOnlyWithCowOverlay,
                }
            ],
            "machine-config": {
                "vcpu_count": self.config.vcpus,
                "mem_size_mib": self.config.mem_mib,
                "smt": false,
            },
            "vsock": {
                "vsock_id": "1",
                "guest_cid": self.config.vsock_cid,
            },
            "command": profile.command,
        }))
    }

    fn validate_config(&self) -> Result<(), SandboxError> {
        if self.config.vcpus == 0 {
            return Err(SandboxError::InvalidLimits(
                "vcpus must be >= 1".to_string(),
            ));
        }
        if self.config.mem_mib < 128 {
            return Err(SandboxError::InvalidLimits(
                "mem_mib must be >= 128 MiB".to_string(),
            ));
        }
        if self.config.vsock_cid < 3 {
            return Err(SandboxError::BackendValidation(
                "vsock_cid must be >= 3 (0/1/2 are reserved)".to_string(),
            ));
        }
        let _ = validate_abs_path(&self.config.kernel_image)?;
        let _ = validate_abs_path(&self.config.rootfs_image)?;
        if self.config.rootfs_mode == RootfsMode::SnapshotRestore {
            let Some(snap) = &self.config.snapshot_dir else {
                return Err(SandboxError::BackendValidation(
                    "SnapshotRestore mode requires snapshot_dir".to_string(),
                ));
            };
            let _ = validate_abs_path(snap)?;
        }
        Ok(())
    }
}

impl SandboxBackend for MicroVmBackend {
    fn name(&self) -> &'static str {
        match self.config.hypervisor {
            VmHypervisor::Firecracker => "firecracker",
            VmHypervisor::AppleVirtualization => "apple-vz",
        }
    }

    fn plan(&self, profile: &SandboxProfile) -> Result<ExecutionPlan, SandboxError> {
        if profile.command.is_empty() {
            return Err(SandboxError::BackendValidation(
                "microVM command cannot be empty".to_string(),
            ));
        }
        let vm_json = self.firecracker_machine_config(profile)?;
        let cgroup = profile.limits.compile_cgroup_plan(&profile.name)?;
        let mut argv = match self.config.hypervisor {
            VmHypervisor::Firecracker => vec![
                "--no-api".to_string(),
                "--id".to_string(),
                profile.name.clone(),
                "--config-file".to_string(),
                format!("/tmp/{}.vm.json", profile.name),
            ],
            VmHypervisor::AppleVirtualization => vec![
                "--kernel".to_string(),
                self.config.kernel_image.display().to_string(),
                "--rootfs".to_string(),
                self.config.rootfs_image.display().to_string(),
                "--cpus".to_string(),
                self.config.vcpus.to_string(),
                "--memory-mib".to_string(),
                self.config.mem_mib.to_string(),
                "--".to_string(),
            ],
        };
        if self.config.hypervisor == VmHypervisor::AppleVirtualization {
            argv.extend(profile.command.iter().cloned());
        }

        let notes = vec![
            format!("hypervisor={}", self.name()),
            format!("vm_config={vm_json}"),
        ];

        Ok(ExecutionPlan {
            program: self.config.launcher.clone(),
            argv,
            env: BTreeMap::new(),
            workdir: profile.workdir.clone(),
            cgroup,
            notes,
        })
    }
}
