//! Gate scope wrapping, gate admission control, and live cgroup observability for fleet views.

use std::process::Command;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::exec::{
    AdmissionDecision, check_admission, execution_scope_name, parse_memory_events_key,
    read_host_avail_bytes, read_slice_held_bytes, slice_stem,
};
use super::{ActiveEnvelope, ScopeLimits, run_systemctl};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateScopeSpec {
    pub(crate) slice: String,
    pub(crate) manager_cg: String,
    pub(crate) scope: String,
    pub(crate) limits: ScopeLimits,
}

pub(crate) fn gate_scope_name(slice: &str, task_id: i64, n: u64) -> String {
    format!("{}-gate-{task_id}-{n}.scope", slice_stem(slice))
}

pub(crate) fn next_gate_scope(
    active: &ActiveEnvelope,
    task_id: i64,
    start_n: u64,
) -> Option<GateScopeSpec> {
    let ActiveEnvelope::Systemd {
        manager_cg,
        settings,
    } = active
    else {
        return None;
    };
    let (mut n, max_n) = (start_n.max(1), start_n.max(1).saturating_add(64));
    let mut scope = gate_scope_name(&settings.slice, task_id, n);
    while n < max_n {
        let load = run_systemctl(&["--user", "show", "-p", "LoadState", "--value", "--", &scope]);
        if load.as_deref().map(str::trim) == Ok("not-found") || load.is_err() {
            break;
        }
        n += 1;
        scope = gate_scope_name(&settings.slice, task_id, n);
    }
    Some(GateScopeSpec {
        slice: settings.slice.clone(),
        manager_cg: manager_cg.clone(),
        scope,
        limits: settings.gate,
    })
}

pub(crate) fn gate_scope_command(spec: &GateScopeSpec, runner: &Command) -> Command {
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        &format!("--slice={}", spec.slice),
        &format!("--unit={}", spec.scope),
        &format!("--property=MemoryHigh={}", spec.limits.high),
        &format!("--property=MemoryMax={}", spec.limits.max),
        &format!("--property=MemorySwapMax={}", spec.limits.swap),
        "--property=OOMPolicy=stop",
        "--",
        "/usr/bin/env",
        "-i",
    ])
    .arg(runner.get_program())
    .args(runner.get_args());
    cmd
}

pub(crate) fn check_gate_admission(
    store: &PostgresStore,
    active: &ActiveEnvelope,
    task_id: i64,
) -> Result<bool, String> {
    let ActiveEnvelope::Systemd {
        manager_cg,
        settings,
    } = active
    else {
        return Ok(true);
    };
    let decision = check_admission(
        read_slice_held_bytes(manager_cg, &settings.slice),
        settings.slice_max,
        read_host_avail_bytes(),
        settings.gate.max,
    );
    let open_wait = store
        .admission_open_wait("gate", "task", task_id)
        .map_err(|e| e.to_string())?;
    match decision {
        AdmissionDecision::Wait {
            measure,
            measured_bytes,
            threshold_bytes,
        } => {
            if open_wait.is_none() {
                store
                    .host_record(&json!({
                        "type": "admission.waiting", "kind": "gate", "task": task_id,
                        "envelope_bytes": settings.gate.max, "measure": measure.as_str(),
                        "measured_bytes": measured_bytes, "threshold_bytes": threshold_bytes,
                    }))
                    .map_err(|e| e.to_string())?;
            }
            Ok(false)
        }
        AdmissionDecision::Fit => {
            if let Some(wait_at_ms) = open_wait {
                let now_ms = store.database_now_ms().map_err(|e| e.to_string())?;
                let waited_ms =
                    u64::try_from(now_ms.saturating_sub(wait_at_ms).max(0)).unwrap_or(0);
                store
                    .host_record(&json!({
                        "type": "admission.admitted", "kind": "gate", "task": task_id,
                        "envelope_bytes": settings.gate.max, "waited_ms": waited_ms,
                    }))
                    .map_err(|e| e.to_string())?;
            }
            Ok(true)
        }
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= GIB && bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= MIB {
        let t = bytes.saturating_mul(10) / MIB;
        format!("{}.{} MiB", t / 10, t % 10)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn read_u64(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub(crate) fn read_cgroup_stats(dir: &str) -> Option<Value> {
    let cur = read_u64(&format!("{dir}/memory.current"))?;
    let ev = std::fs::read_to_string(format!("{dir}/memory.events"))
        .ok()
        .as_deref()
        .and_then(|t| parse_memory_events_key(t, "high"));
    Some(json!({
        "memory_current": cur, "memory_peak": read_u64(&format!("{dir}/memory.peak")),
        "memory_high": read_u64(&format!("{dir}/memory.high")), "memory_max": read_u64(&format!("{dir}/memory.max")),
        "memory_swap_current": read_u64(&format!("{dir}/memory.swap.current")), "memory_high_events": ev,
    }))
}

fn manager_cg() -> Option<String> {
    run_systemctl(&["--user", "show", "-p", "ControlGroup", "--value"])
        .ok()
        .filter(|s| s.starts_with('/'))
}

pub(crate) fn slice_report(host_envelope: &Value) -> Value {
    let mut out = host_envelope.clone();
    if let (Some(obj), Some("systemd"), Some(slice), Some(cg)) = (
        out.as_object_mut(),
        host_envelope.get("state").and_then(Value::as_str),
        host_envelope.get("slice").and_then(Value::as_str),
        manager_cg(),
    ) && let Some(stats) = read_cgroup_stats(&format!("/sys/fs/cgroup{cg}/{slice}"))
    {
        obj.insert("cgroup".to_string(), stats);
    }
    out
}

pub(crate) fn enrich_fleet(agents: &mut Value, host_envelope: &Value, open_waits: &Value) {
    let Some(rows) = agents.as_array_mut() else {
        return;
    };
    let slice_ctx = (host_envelope.get("state").and_then(Value::as_str) == Some("systemd"))
        .then(|| {
            Some((
                manager_cg()?,
                host_envelope.get("slice")?.as_str()?.to_string(),
            ))
        })
        .flatten();
    let waits = open_waits.as_array().map_or(&[][..], Vec::as_slice);
    for row in rows {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        if let Some(id) = obj.get("agent_id").and_then(Value::as_str)
            && let Some(w) = waits
                .iter()
                .find(|w| w.get("agent_id").and_then(Value::as_str) == Some(id))
        {
            obj.insert("admission_waiting".to_string(), w.clone());
        }
        if obj.get("live").and_then(Value::as_bool) == Some(true)
            && let Some((cg, slice)) = &slice_ctx
            && let Some(exec_id) = obj.get("execution_id").and_then(Value::as_str)
        {
            let scope = execution_scope_name(slice, exec_id);
            if let Some(mut stats) =
                read_cgroup_stats(&format!("/sys/fs/cgroup{cg}/{slice}/{scope}"))
            {
                stats["scope"] = json!(scope);
                obj.insert("envelope".to_string(), stats);
            }
        }
    }
}
