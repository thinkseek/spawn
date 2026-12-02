//! Cgroups v2 resource limits and delegation plans (`#388` / objective 029).

use serde::{Deserialize, Serialize};

use crate::backend::SandboxError;

/// Resource limits enforced on a sandboxed workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ResourceLimits {
    /// Hard memory ceiling (`MemoryMax` in cgroups v2), in bytes.
    pub memory_max_bytes: Option<u64>,
    /// CPU bandwidth limit as `(quota_us, period_us)` (`cpu.max`).
    pub cpu_quota_us: Option<(u64, u64)>,
    /// Maximum number of tasks/threads (`pids.max` / `TasksMax`).
    pub pids_max: Option<u32>,
    /// Open file descriptor soft/hard limit (`RLIMIT_NOFILE`).
    pub nofile_limit: Option<u64>,
    /// Wall-clock timeout in seconds enforced by the runner.
    pub wall_timeout_secs: Option<u64>,
    /// Optional cgroup v2 subtree name delegated into the sandbox (`Delegate=yes`),
    /// enabling systemd/cgroup-aware tests (such as objective 029) to run safely.
    pub delegate_cgroup_subtree: Option<String>,
}

/// Validated cgroup v2 scope properties rendered for `systemd-run --user --scope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupV2Plan {
    /// Systemd unit/scope name.
    pub scope_name: String,
    /// Key-value properties passed as `-p KEY=VAL`.
    pub properties: Vec<(String, String)>,
    /// Whether subtree delegation is requested (`Delegate=yes`).
    pub delegated: bool,
}

impl ResourceLimits {
    /// Validate limits and compile a [`CgroupV2Plan`] if any cgroup property is active.
    pub fn compile_cgroup_plan(
        &self,
        scope_name: &str,
    ) -> Result<Option<CgroupV2Plan>, SandboxError> {
        if let Some(mem) = self.memory_max_bytes
            && mem == 0
        {
            return Err(SandboxError::InvalidLimits(
                "memory_max_bytes must be > 0".to_string(),
            ));
        }
        if let Some((quota, period)) = self.cpu_quota_us
            && (quota == 0 || period == 0)
        {
            return Err(SandboxError::InvalidLimits(
                "cpu_quota_us quota and period must both be > 0".to_string(),
            ));
        }
        if let Some(pids) = self.pids_max
            && pids == 0
        {
            return Err(SandboxError::InvalidLimits(
                "pids_max must be > 0".to_string(),
            ));
        }
        if let Some(subtree) = &self.delegate_cgroup_subtree
            && (subtree.is_empty()
                || subtree.contains('\0')
                || subtree.contains("..")
                || subtree.starts_with('/'))
        {
            return Err(SandboxError::InvalidLimits(format!(
                "invalid delegate_cgroup_subtree `{subtree}`"
            )));
        }

        let mut properties = Vec::new();
        if let Some(mem) = self.memory_max_bytes {
            properties.push(("MemoryMax".to_string(), mem.to_string()));
        }
        if let Some((quota, period)) = self.cpu_quota_us {
            let pct = (quota.saturating_mul(100)) / period;
            let pct = pct.max(1);
            properties.push(("CPUQuota".to_string(), format!("{pct}%")));
        }
        if let Some(pids) = self.pids_max {
            properties.push(("TasksMax".to_string(), pids.to_string()));
        }
        let delegated = self.delegate_cgroup_subtree.is_some();
        if delegated {
            properties.push(("Delegate".to_string(), "yes".to_string()));
        }

        if properties.is_empty() {
            return Ok(None);
        }

        Ok(Some(CgroupV2Plan {
            scope_name: scope_name.to_string(),
            properties,
            delegated,
        }))
    }
}
