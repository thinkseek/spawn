//! Gates in transient units of the user's systemd manager, which a restart
//! of the integrator no longer reaches ([`UnitRun`]).

use super::bounded::Run;
use super::control::{STOPPED, stopped};
use super::failure::{GateFailure, failed};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

/// The evidence of a gate whose runner ended without writing the gate's
/// status (`on` `runner`; design-gate-survives-restart.md D6): a reboot, an
/// OOM kill of its unit, a stop from outside. No verdict is guessed from
/// what the gate printed: a host fault, judged again after the backoff, and
/// counted toward the cap (an OOM may be the candidate's).
pub(crate) const ABANDONED: &str = "abandoned";

/// Whether this host runs gates in units of their own: a systemd user
/// manager answers (`systemctl --user is-system-running` says running,
/// degraded, starting or initializing). Read once, at the integrator's
/// start.
pub(crate) fn units_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .is_some_and(|said| {
            matches!(
                said.trim(),
                "running" | "degraded" | "starting" | "initializing"
            )
        })
}

/// The unit a gate run in `directory` runs in: its private directory's name
/// (`spawn-gate-<pid>-<nonce>-<n>`, unique on this host).
pub(crate) fn unit_name(directory: &Path) -> String {
    format!(
        "{}.service",
        directory
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    )
}

/// Stop a gate's unit, and everything in it (`KillMode=control-group`).
pub(crate) fn stop_unit(unit: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "--", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// The main process of `unit` while it runs.
fn unit_main(unit: &str) -> Option<spawn_host::process::ProcessId> {
    let out = Command::new("systemctl")
        .args([
            "--user",
            "show",
            "--property=MainPID",
            "--value",
            "--",
            unit,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    (pid > 0).then(|| spawn_host::process::ProcessId::of(pid))
}

/// What `<directory>/runner` says of a gate's unit: its name, its main
/// process (pid and start time, P6's rule), when it started and its wall
/// clock; written when the unit starts, read by whoever waits on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnitRun {
    pub(crate) unit: String,
    pub(crate) runner: Option<spawn_host::process::ProcessId>,
    pub(crate) started_ms: i64,
    pub(crate) limit_s: u64,
}

impl UnitRun {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({"unit": self.unit,
                           "runner": self.runner.as_ref().map(spawn_host::process::ProcessId::record),
                           "started_ms": self.started_ms, "limit_s": self.limit_s})
    }

    pub(crate) fn read(directory: &Path) -> Option<Self> {
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(directory.join("runner.json")).ok()?)
                .ok()?;
        Some(Self {
            unit: value.get("unit")?.as_str()?.to_string(),
            runner: value
                .get("runner")
                .and_then(serde_json::Value::as_str)
                .and_then(spawn_host::process::ProcessId::parse),
            started_ms: value.get("started_ms")?.as_i64()?,
            limit_s: value.get("limit_s")?.as_u64()?,
        })
    }
}

pub(super) fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

/// Run `runner` (the runner and its arguments) in a transient unit of the
/// user's systemd manager, `systemd-run --user --unit=<unit_name>`, bounded
/// by `limit` (`RuntimeMaxSec=`, so the bound holds whoever waits) and this
/// thread's stop (the unit is stopped). Its outcome is the runner's files:
/// `<directory>/status` is the one sign the gate is done. Waits for it
/// ([`wait_unit`]); the returned status is the runner's success, its own
/// output nothing (the runner's is in the journal).
pub(super) fn run_unit(
    runner: &Command,
    limit: Duration,
    directory: &Path,
) -> Result<Run, GateFailure> {
    use std::os::unix::process::ExitStatusExt as _;
    if stopped() {
        return Err(GateFailure::Aborted {
            reason: STOPPED.to_string(),
            log: String::new(),
        });
    }
    let unit = unit_name(directory);
    let limit_s = limit.as_secs().max(1);
    let started_ms = now_ms();
    // Named before it starts, so a reader that finds the directory finds
    // the unit too.
    let mut run = UnitRun {
        unit: unit.clone(),
        runner: None,
        started_ms,
        limit_s,
    };
    write_whole(&directory.join("runner.json"), &run.json()).map_err(|error| failed(&error))?;
    let out = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--same-dir",
            &format!("--unit={unit}"),
            "--property=KillMode=control-group",
            &format!("--property=RuntimeMaxSec={limit_s}"),
            "--",
            // The gate's environment is its file alone, as a child's is
            // (env_clear): not the user manager's (INVOCATION_ID, the bus).
            "/usr/bin/env",
            "-i",
        ])
        .arg(runner.get_program())
        .args(runner.get_args())
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed(&error))?;
    if !out.status.success() {
        return Err(GateFailure::Failed(format!(
            "systemd-run {unit}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    run.runner = unit_main(&unit);
    write_whole(&directory.join("runner.json"), &run.json()).map_err(|error| failed(&error))?;
    wait_unit(&run, directory)?;
    Ok(Run {
        status: ExitStatus::from_raw(0),
        stdout: String::new(),
        stderr: String::new(),
    })
}

/// Wait for the gate in `run`'s unit to write its status into `directory`.
/// This thread's stop stops the unit (an abort that says so, with what the
/// gate printed). A runner gone with no status: past its wall clock, a
/// timeout (the unit's `RuntimeMaxSec=` stopped it); before, abandoned
/// ([`ABANDONED`]: a host fault, `on` `runner`).
pub(crate) fn wait_unit(run: &UnitRun, directory: &Path) -> Result<(), GateFailure> {
    let status = directory.join("status");
    let limit_ms = i64::try_from(run.limit_s.saturating_mul(1000)).unwrap_or(i64::MAX);
    loop {
        if status.exists() {
            return Ok(());
        }
        if stopped() {
            stop_unit(&run.unit);
            return Err(GateFailure::Aborted {
                reason: STOPPED.to_string(),
                log: std::fs::read_to_string(directory.join("stdout")).unwrap_or_default(),
            });
        }
        // The runner recorded, else the unit's main process now: a
        // runner.json read before its writer named the pid (the first
        // write names the unit alone), or a pid systemd had not reported
        // yet, is not a runner gone while the unit still runs.
        let gone = !run
            .runner
            .as_ref()
            .is_some_and(spawn_host::process::ProcessId::alive)
            && !unit_main(&run.unit).is_some_and(|runner| runner.alive());
        if gone {
            // The runner's last act is the status's rename: give one in
            // flight a moment before calling it gone.
            std::thread::sleep(Duration::from_millis(300));
            if status.exists() {
                return Ok(());
            }
            // Its directory gone: whoever started the gate read its status
            // and removed it. Nothing was abandoned.
            if !directory.exists() {
                return Err(GateFailure::Reaped);
            }
            stop_unit(&run.unit);
            if now_ms().saturating_sub(run.started_ms) >= limit_ms.saturating_sub(1000) {
                return Err(GateFailure::Timeout);
            }
            let log = std::fs::read_to_string(directory.join("stdout")).unwrap_or_default();
            return Err(GateFailure::HostFault {
                scenario: "gate".to_string(),
                on: "runner".to_string(),
                runs: "no status".to_string(),
                reason: format!(
                    "the gate's runner ({}) ended without writing the gate's status: a reboot, \
                     an OOM kill or a stop from outside",
                    run.unit
                ),
                tree: None,
                log,
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Write `value` to `path` whole: a temporary file renamed over it.
fn write_whole(path: &Path, value: &serde_json::Value) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, format!("{value}\n"))?;
    std::fs::rename(&temporary, path)
}
