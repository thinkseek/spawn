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
    /// Open file descriptor soft/hard limit (`RLIMIT_NOFILE` / `LimitNOFILE`).
    pub nofile_limit: Option<u64>,
    /// Wall-clock timeout in seconds enforced by the runner (`RuntimeMaxSec`).
    pub wall_timeout_secs: Option<u64>,
    /// Optional cgroup v2 subtree name delegated into the sandbox (`Delegate=yes`),
    /// enabling systemd/cgroup-aware tests (such as objective 029) to run safely.
    pub delegate_cgroup_subtree: Option<String>,
    /// Optional systemd slice unit to place the scope in (`--slice=<name>`),
    /// e.g. `spawn-gate.slice`.
    pub cgroup_slice: Option<String>,
}

/// Validated cgroup v2 scope properties rendered for `systemd-run --user --scope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupV2Plan {
    /// Systemd unit/scope name.
    pub scope_name: String,
    /// Key-value properties passed as `--property=KEY=VAL`.
    pub properties: Vec<(String, String)>,
    /// Whether subtree delegation is requested (`Delegate=yes`).
    pub delegated: bool,
    /// Optional slice unit passed as `--slice=<name>`.
    pub slice: Option<String>,
}

impl ResourceLimits {
    /// Whether any cgroup/limit field is set.
    ///
    /// The bwrap backend uses this to fail closed when the systemd scope
    /// wrapper is disabled: plain bwrap cannot enforce any of these fields.
    pub fn has_any_limit(&self) -> bool {
        self.memory_max_bytes.is_some()
            || self.cpu_quota_us.is_some()
            || self.pids_max.is_some()
            || self.nofile_limit.is_some()
            || self.wall_timeout_secs.is_some()
            || self.delegate_cgroup_subtree.is_some()
            || self.cgroup_slice.is_some()
    }

    /// Validate limits and compile a [`CgroupV2Plan`] if any cgroup property or
    /// slice is active.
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
        if let Some(nofile) = self.nofile_limit
            && nofile == 0
        {
            return Err(SandboxError::InvalidLimits(
                "nofile_limit must be > 0".to_string(),
            ));
        }
        if let Some(timeout) = self.wall_timeout_secs
            && timeout == 0
        {
            return Err(SandboxError::InvalidLimits(
                "wall_timeout_secs must be > 0".to_string(),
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
        if let Some(slice) = &self.cgroup_slice
            && (slice.is_empty()
                || slice.contains('\0')
                || slice.contains('/')
                || slice.contains(".."))
        {
            return Err(SandboxError::InvalidLimits(format!(
                "invalid cgroup_slice `{slice}` (expected a slice unit name such as \
                 `spawn-gate.slice`, no path separators)"
            )));
        }

        let mut properties = Vec::new();
        if let Some(mem) = self.memory_max_bytes {
            properties.push(("MemoryMax".to_string(), mem.to_string()));
        }
        if let Some((quota, period)) = self.cpu_quota_us {
            // Exact percentage: never round a sub-1% quota up to 1%, which
            // would silently grant 2x (or more) CPU budget for tight limits.
            properties.push((
                "CPUQuota".to_string(),
                format!("{}%", format_cpu_quota_percent(quota, period)),
            ));
            // Pin the quota period so the percentage is unambiguous and the
            // kernel cgroup period matches the planner's arithmetic.
            properties.push(("CPUQuotaPeriodSec".to_string(), format!("{period}us")));
        }
        if let Some(pids) = self.pids_max {
            properties.push(("TasksMax".to_string(), pids.to_string()));
        }
        if let Some(nofile) = self.nofile_limit {
            properties.push(("LimitNOFILE".to_string(), nofile.to_string()));
        }
        if let Some(timeout) = self.wall_timeout_secs {
            properties.push(("RuntimeMaxSec".to_string(), timeout.to_string()));
        }
        let delegated = self.delegate_cgroup_subtree.is_some();
        if delegated {
            properties.push(("Delegate".to_string(), "yes".to_string()));
        }

        if properties.is_empty() && self.cgroup_slice.is_none() {
            return Ok(None);
        }

        Ok(Some(CgroupV2Plan {
            scope_name: scope_name.to_string(),
            properties,
            delegated,
            slice: self.cgroup_slice.clone(),
        }))
    }
}

/// Format `quota / period * 100` as an exact decimal percentage with up to
/// six fractional digits, trimming trailing zeros.
///
/// Examples: `(500, 100_000) => "0.5"`, `(1, 1_000) => "0.1"`,
/// `(200_000, 100_000) => "200"`, `(333, 1_000) => "33.3"`.
pub fn format_cpu_quota_percent(quota_us: u64, period_us: u64) -> String {
    // scaled = percent * 1_000_000, computed in u128 to avoid overflow.
    let scaled = u128::from(quota_us)
        .saturating_mul(100)
        .saturating_mul(1_000_000)
        / u128::from(period_us);
    let whole = scaled / 1_000_000;
    let frac = (scaled % 1_000_000) as u32;
    if frac == 0 {
        whole.to_string()
    } else {
        let frac_str = format!("{frac:06}").trim_end_matches('0').to_string();
        format!("{whole}.{frac_str}")
    }
}

#[cfg(test)]
mod tests {
    use super::format_cpu_quota_percent;

    #[test]
    fn cpu_percent_is_exact_below_one_percent() {
        assert_eq!(format_cpu_quota_percent(500, 100_000), "0.5");
        assert_eq!(format_cpu_quota_percent(1, 1_000), "0.1");
        assert_eq!(format_cpu_quota_percent(250, 100_000), "0.25");
        assert_eq!(format_cpu_quota_percent(200_000, 100_000), "200");
        assert_eq!(format_cpu_quota_percent(333, 1_000), "33.3");
    }
}
