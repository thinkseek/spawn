//! Execution scope command wrapping, OOM inspection/reset, and execution admission control.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use spawn_core::command::Claimed;
use spawn_core::port::{ExecutionAdmission, StoreError};
use spawn_postgres::PostgresStore;

use super::{
    ActiveEnvelope, ENV_EXEC_HIGH, ENV_EXEC_MAX, ENV_EXEC_SWAP, ENV_MANAGER_CG, ENV_SLICE,
    ScopeLimits, run_systemctl,
};

const ADMISSION_RETRY: Duration = Duration::from_millis(500);
const SCOPE_SETTLE_POLLS: usize = 20;
const SCOPE_SETTLE_SLEEP: Duration = Duration::from_millis(100);

pub(crate) fn slice_stem(slice: &str) -> &str {
    slice.strip_suffix(".slice").unwrap_or(slice)
}

pub(crate) fn execution_scope_name(slice: &str, execution_id: &str) -> String {
    format!("{}-{execution_id}.scope", slice_stem(slice))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScopeOom {
    pub(crate) scope: String,
    pub(crate) memory_max: u64,
    pub(crate) oom_kills: u64,
    pub(crate) memory_peak: Option<u64>,
}

impl ScopeOom {
    pub(crate) fn to_evidence_json(&self) -> Value {
        let mut o = json!({"memory_limit": true, "scope": self.scope, "memory_max": self.memory_max, "oom_kills": self.oom_kills});
        if let Some(peak) = self.memory_peak {
            o["memory_peak"] = json!(peak);
        }
        o
    }
}

pub(crate) fn parse_memory_events_key(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut p = line.split_whitespace();
        (p.next()? == key).then(|| p.next()?.parse().ok())?
    })
}

pub(crate) fn classify_scope_oom(
    scope: &str,
    memory_max: u64,
    cgroup_oom: u64,
    unit_result: Option<&str>,
    memory_peak: Option<u64>,
) -> Option<ScopeOom> {
    if cgroup_oom == 0 && unit_result.is_none_or(|r| r.trim() != "oom-kill") {
        return None;
    }
    Some(ScopeOom {
        scope: scope.to_string(),
        memory_max,
        oom_kills: cgroup_oom.max(1),
        memory_peak,
    })
}

fn read_cgroup_oom_and_peak(dir: &str) -> (u64, Option<u64>) {
    let oom = std::fs::read_to_string(format!("{dir}/memory.events"))
        .ok()
        .as_deref()
        .and_then(|t| parse_memory_events_key(t, "oom_kill"))
        .unwrap_or(0);
    let peak = std::fs::read_to_string(format!("{dir}/memory.peak"))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok());
    (oom, peak)
}

#[derive(Default)]
struct ScopeUnitState {
    active: String,
    load: String,
    result: Option<String>,
    peak: Option<u64>,
}

fn is_busy_state(active: &str) -> bool {
    matches!(
        active,
        "active" | "activating" | "deactivating" | "reloading"
    )
}

fn query_scope_state(scope: &str) -> Option<ScopeUnitState> {
    let txt = run_systemctl(&[
        "--user",
        "show",
        "-p",
        "ActiveState",
        "-p",
        "LoadState",
        "-p",
        "Result",
        "-p",
        "MemoryPeak",
        "--",
        scope,
    ])
    .ok()?;
    let mut state = ScopeUnitState::default();
    for line in txt.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k {
            "ActiveState" => state.active = v.to_string(),
            "LoadState" => state.load = v.to_string(),
            "Result" if !v.is_empty() => state.result = Some(v.to_string()),
            "MemoryPeak" => state.peak = v.parse::<u64>().ok().filter(|&n| n < u64::MAX),
            _ => {}
        }
    }
    Some(state)
}

pub(crate) fn inspect_and_reset_scope(
    manager_cg: &str,
    slice: &str,
    scope: &str,
    memory_max: u64,
) -> Option<ScopeOom> {
    let dir = format!("/sys/fs/cgroup{manager_cg}/{slice}/{scope}");
    let (mut oom, mut cg_peak) = read_cgroup_oom_and_peak(&dir);
    let mut state = ScopeUnitState::default();
    for step in 0..SCOPE_SETTLE_POLLS {
        let Some(s) = query_scope_state(scope) else {
            break;
        };
        state = s;
        if !is_busy_state(&state.active) || state.load == "not-found" {
            break;
        }
        if step + 1 < SCOPE_SETTLE_POLLS {
            std::thread::sleep(SCOPE_SETTLE_SLEEP);
            if oom == 0 || cg_peak.is_none() {
                let (o2, p2) = read_cgroup_oom_and_peak(&dir);
                oom = oom.max(o2);
                cg_peak = cg_peak.or(p2);
            }
        }
    }
    if is_busy_state(&state.active) {
        let _ = run_systemctl(&["--user", "stop", "--", scope]);
        if let Some(s) = query_scope_state(scope) {
            state = s;
        }
    }
    if state.load != "not-found" {
        let _ = run_systemctl(&["--user", "reset-failed", "--", scope]);
    }
    classify_scope_oom(
        scope,
        memory_max,
        oom,
        state.result.as_deref(),
        cg_peak.or(state.peak),
    )
}

#[derive(Debug, Clone)]
pub(crate) struct ExecutionScopeEnv {
    pub(crate) slice: String,
    pub(crate) manager_cg: String,
    pub(crate) scope: String,
    pub(crate) limits: ScopeLimits,
}

pub(crate) fn execution_scope_from_lookup(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<ExecutionScopeEnv> {
    let (slice, manager_cg, id) = (
        lookup(ENV_SLICE)?,
        lookup(ENV_MANAGER_CG)?,
        lookup("SPAWN_EXECUTION_ID")?,
    );
    Some(ExecutionScopeEnv {
        scope: execution_scope_name(&slice, &id),
        slice,
        manager_cg,
        limits: ScopeLimits {
            high: lookup(ENV_EXEC_HIGH)?.parse().ok()?,
            max: lookup(ENV_EXEC_MAX)?.parse().ok()?,
            swap: lookup(ENV_EXEC_SWAP)?.parse().ok()?,
        },
    })
}

pub(crate) fn execution_scope_command(
    env: &ExecutionScopeEnv,
    program: &str,
    args: &[String],
) -> Command {
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        &format!("--slice={}", env.slice),
        &format!("--unit={}", env.scope),
        &format!("--property=MemoryHigh={}", env.limits.high),
        &format!("--property=MemoryMax={}", env.limits.max),
        &format!("--property=MemorySwapMax={}", env.limits.swap),
        "--property=OOMPolicy=stop",
        "--",
        program,
    ])
    .args(args);
    cmd
}

pub(crate) fn parse_memory_limit_evidence(evidence: Option<&str>) -> Option<Value> {
    let text = evidence?.trim();
    let val: Value = text
        .starts_with('{')
        .then(|| serde_json::from_str(text).ok())??;
    (val.get("memory_limit").and_then(Value::as_bool) == Some(true)
        && val
            .get("scope")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && val.get("memory_max").and_then(Value::as_u64).is_some()
        && val
            .get("oom_kills")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0))
    .then_some(val)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Measure {
    Slice,
    Host,
}

impl Measure {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Slice => "slice",
            Self::Host => "host",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionDecision {
    Fit,
    Wait {
        measure: Measure,
        measured_bytes: u64,
        threshold_bytes: u64,
    },
}

pub(crate) fn check_admission(
    slice_held: Option<u64>,
    slice_max: u64,
    host_avail: Option<u64>,
    envelope_max: u64,
) -> AdmissionDecision {
    let threshold = slice_max.saturating_sub(envelope_max);
    if let Some(held) = slice_held
        && held > threshold
    {
        return AdmissionDecision::Wait {
            measure: Measure::Slice,
            measured_bytes: held,
            threshold_bytes: threshold,
        };
    }
    if let Some(avail) = host_avail
        && avail < envelope_max
    {
        return AdmissionDecision::Wait {
            measure: Measure::Host,
            measured_bytes: avail,
            threshold_bytes: envelope_max,
        };
    }
    AdmissionDecision::Fit
}

pub(crate) fn parse_memory_stat_held(text: &str) -> Option<u64> {
    let (mut sum, mut seen) = (0_u64, false);
    for line in text.lines() {
        let mut p = line.split_whitespace();
        if matches!(p.next(), Some("anon" | "shmem"))
            && let Some(bytes) = p.next().and_then(|v| v.parse::<u64>().ok())
        {
            sum = sum.saturating_add(bytes);
            seen = true;
        }
    }
    seen.then_some(sum)
}

pub(crate) fn read_slice_held_bytes(manager_cg: &str, slice: &str) -> Option<u64> {
    parse_memory_stat_held(
        &std::fs::read_to_string(format!("/sys/fs/cgroup{manager_cg}/{slice}/memory.stat")).ok()?,
    )
}

pub(crate) fn parse_meminfo_available_bytes(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let mut p = line.strip_prefix("MemAvailable:")?.split_whitespace();
        let val = p.next()?.parse::<u64>().ok()?;
        (p.next()? == "kB").then(|| val.saturating_mul(1024))
    })
}

pub(crate) fn read_host_avail_bytes() -> Option<u64> {
    parse_meminfo_available_bytes(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

pub(crate) struct HostExecutionAdmission {
    store: Arc<PostgresStore>,
    slice: String,
    manager_cg: String,
    slice_max: u64,
    exec_max: u64,
}

impl HostExecutionAdmission {
    pub(crate) fn from_active(
        store: Arc<PostgresStore>,
        active: &ActiveEnvelope,
    ) -> Option<Arc<dyn ExecutionAdmission>> {
        let ActiveEnvelope::Systemd {
            manager_cg,
            settings,
        } = active
        else {
            return None;
        };
        Some(Arc::new(Self {
            store,
            slice: settings.slice.clone(),
            manager_cg: manager_cg.clone(),
            slice_max: settings.slice_max,
            exec_max: settings.exec.max,
        }))
    }
}

impl ExecutionAdmission for HostExecutionAdmission {
    fn check(&self, claimed: &Claimed) -> Result<Option<Duration>, StoreError> {
        let cmd_id = i64::try_from(claimed.command_id.0).unwrap_or(i64::MAX);
        let decision = check_admission(
            read_slice_held_bytes(&self.manager_cg, &self.slice),
            self.slice_max,
            read_host_avail_bytes(),
            self.exec_max,
        );
        let open_wait = self
            .store
            .admission_open_wait("execution", "command_id", cmd_id)?;
        match decision {
            AdmissionDecision::Wait {
                measure,
                measured_bytes,
                threshold_bytes,
            } => {
                if open_wait.is_none() {
                    self.store.host_record(&json!({
                        "type": "admission.waiting", "kind": "execution",
                        "agent_id": claimed.agent_id.as_str(), "session_id": claimed.session_id.as_str(),
                        "command_id": cmd_id, "envelope_bytes": self.exec_max,
                        "measure": measure.as_str(), "measured_bytes": measured_bytes, "threshold_bytes": threshold_bytes,
                    }))?;
                }
                Ok(Some(ADMISSION_RETRY))
            }
            AdmissionDecision::Fit => {
                if let Some(wait_at_ms) = open_wait {
                    let waited_ms = u64::try_from(
                        self.store
                            .database_now_ms()?
                            .saturating_sub(wait_at_ms)
                            .max(0),
                    )
                    .unwrap_or(0);
                    self.store.host_record(&json!({
                        "type": "admission.admitted", "kind": "execution",
                        "agent_id": claimed.agent_id.as_str(), "session_id": claimed.session_id.as_str(),
                        "command_id": cmd_id, "envelope_bytes": self.exec_max, "waited_ms": waited_ms,
                    }))?;
                }
                Ok(None)
            }
        }
    }
}
