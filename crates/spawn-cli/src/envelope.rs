//! Per-execution and per-gate systemd resource-envelope settings and slice activation (objective 029).

use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

const KIB: u64 = 1024;
const GIB: u64 = 1024 * 1024 * 1024;
pub(crate) const ENV_SLICE: &str = "SPAWN_ENVELOPE_SLICE";
pub(crate) const ENV_MANAGER_CG: &str = "SPAWN_ENVELOPE_MANAGER_CG";
pub(crate) const ENV_EXEC_HIGH: &str = "SPAWN_ENVELOPE_EXEC_HIGH";
pub(crate) const ENV_EXEC_MAX: &str = "SPAWN_ENVELOPE_EXEC_MAX";
pub(crate) const ENV_EXEC_SWAP: &str = "SPAWN_ENVELOPE_EXEC_SWAP";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvelopeMode {
    Systemd,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScopeLimits {
    pub(crate) high: u64,
    pub(crate) max: u64,
    pub(crate) swap: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvelopeSettings {
    pub(crate) mode: EnvelopeMode,
    pub(crate) slice: String,
    pub(crate) slice_high: u64,
    pub(crate) slice_max: u64,
    pub(crate) cpu_weight: u64,
    pub(crate) exec: ScopeLimits,
    pub(crate) gate: ScopeLimits,
}

fn sz_env(
    get: &dyn Fn(&str) -> Option<String>,
    var: &str,
    def: u64,
    zero: bool,
) -> Result<u64, String> {
    match get(var) {
        None => Ok(def),
        Some(raw) => parse_size(&raw, zero).map_err(|e| format!("{var}={raw:?}: {e}")),
    }
}

fn parse_limits(
    get: &dyn Fn(&str) -> Option<String>,
    kind: &str,
    slice_max: u64,
) -> Result<ScopeLimits, String> {
    let (hk, mk, sk) = (
        format!("SPAWN_{kind}_MEMORY_HIGH"),
        format!("SPAWN_{kind}_MEMORY_MAX"),
        format!("SPAWN_{kind}_MEMORY_SWAP_MAX"),
    );
    let high = sz_env(get, &hk, 10 * GIB, false)?;
    let max = sz_env(get, &mk, 12 * GIB, false)?;
    let swap = sz_env(get, &sk, 4 * GIB, true)?;
    if high > max {
        return Err(format!("{hk} ({high}) exceeds {mk} ({max})"));
    }
    if max > slice_max {
        return Err(format!(
            "{mk} ({max}) exceeds SPAWN_SLICE_MEMORY_MAX ({slice_max})"
        ));
    }
    Ok(ScopeLimits { high, max, swap })
}

impl EnvelopeSettings {
    pub(crate) fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, String> {
        let get = |k: &str| {
            lookup(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let mode = match get("SPAWN_ENVELOPE").as_deref() {
            None | Some("systemd") => EnvelopeMode::Systemd,
            Some("off") => EnvelopeMode::Off,
            Some(v) => return Err(format!("SPAWN_ENVELOPE={v:?} must be `systemd` or `off`")),
        };
        let slice = get("SPAWN_SLICE").unwrap_or_else(|| "spawn.slice".to_string());
        let stem = slice.strip_suffix(".slice").unwrap_or("");
        if stem.is_empty()
            || !stem
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err(format!(
                "SPAWN_SLICE={slice:?} must be a valid `<stem>.slice`"
            ));
        }
        let slice_high = sz_env(&get, "SPAWN_SLICE_MEMORY_HIGH", 16 * GIB, false)?;
        let slice_max = sz_env(&get, "SPAWN_SLICE_MEMORY_MAX", 20 * GIB, false)?;
        if slice_high > slice_max {
            return Err(format!(
                "SPAWN_SLICE_MEMORY_HIGH ({slice_high}) exceeds SPAWN_SLICE_MEMORY_MAX ({slice_max})"
            ));
        }
        let cpu_weight = match get("SPAWN_SLICE_CPU_WEIGHT") {
            None => 50,
            Some(r) => r
                .parse::<u64>()
                .ok()
                .filter(|w| (1..=10_000).contains(w))
                .ok_or_else(|| format!("SPAWN_SLICE_CPU_WEIGHT={r:?} must be 1..=10000"))?,
        };
        let exec = parse_limits(&get, "EXECUTION", slice_max)?;
        let gate = parse_limits(&get, "GATE", slice_max)?;
        Ok(Self {
            mode,
            slice,
            slice_high,
            slice_max,
            cpu_weight,
            exec,
            gate,
        })
    }
}

pub(crate) fn parse_size(raw: &str, allow_zero: bool) -> Result<u64, String> {
    let s = raw.trim();
    let (digits, mult) = match s.as_bytes().last().copied() {
        Some(b'K' | b'k') => (&s[..s.len() - 1], KIB),
        Some(b'M' | b'm') => (&s[..s.len() - 1], KIB * KIB),
        Some(b'G' | b'g') => (&s[..s.len() - 1], GIB),
        Some(b'T' | b't') => (&s[..s.len() - 1], GIB * KIB),
        _ => (s, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid size {raw:?}"));
    }
    let bytes = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("size out of range {raw:?}"))?;
    if bytes == 0 && !allow_zero {
        return Err(format!("size {raw:?} must be > 0"));
    }
    Ok(bytes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActiveEnvelope {
    Systemd {
        manager_cg: String,
        settings: EnvelopeSettings,
    },
    Unavailable {
        error: String,
    },
    Off,
}

impl ActiveEnvelope {
    pub(crate) fn activate(settings: EnvelopeSettings) -> Self {
        if settings.mode == EnvelopeMode::Off {
            return Self::Off;
        }
        match probe_and_configure_slice(&settings) {
            Ok(manager_cg) => Self::Systemd {
                manager_cg,
                settings,
            },
            Err(error) => Self::Unavailable { error },
        }
    }

    pub(crate) fn record_payload(&self) -> Value {
        match self {
            Self::Systemd { settings: s, .. } => json!({
                "type": "host.envelope",
                "state": "systemd",
                "slice": s.slice,
                "memory_high": s.slice_high,
                "memory_max": s.slice_max,
                "cpu_weight": s.cpu_weight,
                "execution_memory_high": s.exec.high,
                "execution_memory_max": s.exec.max,
                "execution_memory_swap_max": s.exec.swap,
                "gate_memory_high": s.gate.high,
                "gate_memory_max": s.gate.max,
                "gate_memory_swap_max": s.gate.swap,
            }),
            Self::Unavailable { error } => {
                json!({"type": "host.envelope", "state": "unavailable", "error": error})
            }
            Self::Off => json!({"type": "host.envelope", "state": "off"}),
        }
    }

    pub(crate) fn record_if_changed(&self, store: &PostgresStore) -> Result<bool, String> {
        let want = self.record_payload();
        let existing = store.host_envelope().map_err(|e| e.to_string())?;
        if envelope_record_matches(&existing, &want) {
            return Ok(false);
        }
        store.host_record(&want).map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub(crate) fn launch_env(
        &self,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<(String, String)> {
        let Self::Systemd {
            manager_cg,
            settings: s,
        } = self
        else {
            return Vec::new();
        };
        let mut vars = vec![
            (ENV_SLICE.into(), s.slice.clone()),
            (ENV_MANAGER_CG.into(), manager_cg.clone()),
            (ENV_EXEC_HIGH.into(), s.exec.high.to_string()),
            (ENV_EXEC_MAX.into(), s.exec.max.to_string()),
            (ENV_EXEC_SWAP.into(), s.exec.swap.to_string()),
        ];
        for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            if let Some(val) = lookup(key) {
                vars.push((key.into(), val));
            }
        }
        vars
    }
}

pub(crate) fn envelope_record_matches(existing: &Value, want: &Value) -> bool {
    existing
        .as_object()
        .zip(want.as_object())
        .is_some_and(|(o, n)| n.iter().all(|(k, v)| o.get(k) == Some(v)))
}

pub(crate) fn run_systemctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("systemctl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("systemctl {} failed", args.join(" "))
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn probe_and_configure_slice(s: &EnvelopeSettings) -> Result<String, String> {
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        return Err("cgroup v2 is not mounted at /sys/fs/cgroup".into());
    }
    let cg = run_systemctl(&["--user", "show", "-p", "ControlGroup", "--value"])?;
    if !cg.starts_with('/') {
        return Err("systemd user manager reported no ControlGroup".into());
    }
    let cg_dir = format!("/sys/fs/cgroup{cg}");
    let sub = std::fs::read_to_string(format!("{cg_dir}/cgroup.subtree_control"))
        .map_err(|e| format!("read {cg_dir}/cgroup.subtree_control: {e}"))?;
    if !sub.split_whitespace().any(|c| c == "memory") {
        return Err(format!("memory controller not delegated in {cg_dir}"));
    }
    let (h, m, w) = (
        format!("MemoryHigh={}", s.slice_high),
        format!("MemoryMax={}", s.slice_max),
        format!("CPUWeight={}", s.cpu_weight),
    );
    run_systemctl(&[
        "--user",
        "set-property",
        "--runtime",
        "--",
        &s.slice,
        &h,
        &m,
        &w,
    ])?;
    run_systemctl(&["--user", "start", "--", &s.slice])?;
    Ok(cg)
}

pub(crate) mod exec;
pub(crate) mod gate;
pub(crate) use exec::{
    HostExecutionAdmission, execution_scope_command, execution_scope_from_lookup,
    inspect_and_reset_scope, parse_memory_limit_evidence,
};
pub(crate) use gate::{
    GateScopeSpec, check_gate_admission, enrich_fleet, format_bytes, gate_scope_command,
    next_gate_scope, slice_report,
};

#[cfg(test)]
mod tests;
