//! Gate process execution: private directories, stop/halt controls, bounded runner, systemd transient units,
//! load-guarded retry, and public `judge` entry points.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use super::NO_ROOM_EXIT;
use super::decision::{
    GateFailure, Shortfall, Verdict, decide, extract_failing_tests, failed, failing_scenario_name,
    has_load_timeout_signature, is_check_name, is_scenario_name, no_room, seen_base_check,
};
use super::room::{
    Cpu, DEFAULT_MIN_FREE_GB, DiskSpaceKb, GateHost, GateRequest, LoadPolicy, disk_room_short,
    env_value, host_cores, load_domain_cores, measured_disk_space, measured_load_1m,
    on_shared_server, whole,
};

pub(crate) const STOPPED: &str = "the gate was stopped (an owner's urgent landing)";
pub(crate) const ABANDONED: &str = "abandoned";

const RUNNER: &str = r#"# spawn's gate runner: <dir> <program> [<argument> ...]
# Its own names begin spawn_runner_, which no environment name may (env_file).
spawn_runner_dir=$1
shift
set -a
. "$spawn_runner_dir/env"
set +a
rm -f -- "$spawn_runner_dir/env"
spawn_runner_status=0
"$@" </dev/null >"$spawn_runner_dir/stdout" 2>"$spawn_runner_dir/stderr" || spawn_runner_status=$?
printf '%s\n' "$spawn_runner_status" >"$spawn_runner_dir/status.tmp" &&
    mv -f -- "$spawn_runner_dir/status.tmp" "$spawn_runner_dir/status"
"#;

// --- PrivateDirectory ---

pub(super) struct PrivateDirectory(PathBuf);

thread_local! {
    static HELD: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    static STOP: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    static HALT: RefCell<Option<Arc<Halt>>> = const { RefCell::new(None) };
}

impl PrivateDirectory {
    pub(super) fn adopt(path: PathBuf) -> Self {
        HELD.with(|h| h.borrow_mut().push(path.clone()));
        Self(path)
    }

    #[cfg(test)]
    pub(super) fn create() -> std::io::Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    pub(super) fn create_in(parent: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let ord = NEXT.fetch_add(1, Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = parent.join(format!("spawn-gate-{}-{nonce:x}-{ord}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self::adopt(path))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        HELD.with(|h| h.borrow_mut().retain(|p| *p != self.0));
        crate::integrate::judging::keep_gate(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// --- Stop & Halt Control ---

#[derive(Debug, Default)]
pub(crate) struct Halt {
    flag: AtomicBool,
    group: Mutex<Option<u32>>,
}

impl Halt {
    pub(crate) fn halt(&self) {
        let group = self.group.lock().unwrap_or_else(PoisonError::into_inner);
        self.flag.store(true, Ordering::SeqCst);
        if let Some(g) = *group {
            kill_group(g);
        }
    }

    fn halted(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    fn note(&self, group: Option<u32>) -> bool {
        *self.group.lock().unwrap_or_else(PoisonError::into_inner) = group;
        self.halted()
    }
}

pub(crate) fn stop_with(flag: Arc<AtomicBool>) {
    STOP.with(|s| *s.borrow_mut() = Some(flag));
}

pub(crate) fn halt_with(halt: Arc<Halt>) {
    HALT.with(|s| *s.borrow_mut() = Some(halt));
}

fn this_halt() -> Option<Arc<Halt>> {
    HALT.with(|s| s.borrow().clone())
}

fn stopped() -> bool {
    STOP.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
    })
}

fn park_for_good() -> ! {
    for path in HELD.with(|h| std::mem::take(&mut *h.borrow_mut())) {
        let _ = std::fs::remove_dir_all(&path);
    }
    loop {
        std::thread::park();
    }
}

fn check_stop_or_halt() -> Result<(), GateFailure> {
    if this_halt().is_some_and(|h| h.halted()) {
        park_for_good();
    }
    if stopped() {
        return Err(GateFailure::Aborted {
            reason: STOPPED.to_string(),
            log: String::new(),
        });
    }
    Ok(())
}

fn kill_group(group: u32) {
    if let Some(group) = i32::try_from(group).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
}

fn terminate_child(child: &mut Child, group: u32) {
    kill_group(group);
    let _ = child.kill();
    let _ = child.wait();
}

// --- Bounded Execution ---

#[derive(Debug)]
pub(crate) struct Run {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

pub(crate) fn run_bounded(
    mut command: Command,
    limit: Duration,
    directory: &Path,
) -> Result<Run, GateFailure> {
    use std::os::unix::process::CommandExt as _;
    let halt = this_halt();
    check_stop_or_halt()?;
    let (out_path, err_path) = (directory.join("stdout"), directory.join("stderr"));
    let stdout = std::fs::File::create(&out_path).map_err(|e| failed(&e))?;
    let stderr = std::fs::File::create(&err_path).map_err(|e| failed(&e))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0)
        .spawn()
        .map_err(|e| failed(&e))?;
    let group = child.id();
    if halt.as_ref().is_some_and(|h| h.note(Some(group))) {
        terminate_child(&mut child, group);
        park_for_good();
    }
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(_) if halt.as_ref().is_some_and(|h| h.halted()) => {
                terminate_child(&mut child, group);
                park_for_good();
            }
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                terminate_child(&mut child, group);
                if let Some(h) = &halt {
                    h.note(None);
                }
                return Err(GateFailure::Timeout);
            }
            Ok(None) if stopped() => {
                terminate_child(&mut child, group);
                if let Some(h) = &halt {
                    h.note(None);
                }
                return Err(GateFailure::Aborted {
                    reason: STOPPED.to_string(),
                    log: std::fs::read_to_string(&out_path).unwrap_or_default(),
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => {
                kill_group(group);
                if let Some(h) = &halt {
                    h.note(None);
                }
                return Err(failed(&e));
            }
        }
    };
    kill_group(group);
    if halt.as_ref().is_some_and(|h| h.note(None)) {
        park_for_good();
    }
    Ok(Run {
        status,
        stdout: std::fs::read_to_string(&out_path).unwrap_or_default(),
        stderr: std::fs::read_to_string(&err_path).unwrap_or_default(),
    })
}

// --- Systemd Transient Units ---

pub(crate) fn units_available() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-system-running"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|s| {
            matches!(
                s.trim(),
                "running" | "degraded" | "starting" | "initializing"
            )
        })
}

pub(crate) fn unit_name(directory: &Path) -> String {
    format!(
        "{}.service",
        directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    )
}

pub(crate) fn stop_unit(unit: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "--", unit])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnitRun {
    pub(crate) unit: String,
    pub(crate) runner: Option<spawn_host::process::ProcessId>,
    pub(crate) started_ms: i64,
    pub(crate) limit_s: u64,
}

impl UnitRun {
    fn write(&self, directory: &Path) -> Result<(), GateFailure> {
        let val = serde_json::json!({
            "unit": self.unit,
            "runner": self.runner.as_ref().map(spawn_host::process::ProcessId::record),
            "started_ms": self.started_ms, "limit_s": self.limit_s,
        });
        let path = directory.join("runner.json");
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, format!("{val}\n"))
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| failed(&e))
    }

    pub(crate) fn read(directory: &Path) -> Option<Self> {
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(directory.join("runner.json")).ok()?)
                .ok()?;
        Some(Self {
            unit: v.get("unit")?.as_str()?.to_string(),
            runner: v
                .get("runner")
                .and_then(serde_json::Value::as_str)
                .and_then(spawn_host::process::ProcessId::parse),
            started_ms: v.get("started_ms")?.as_i64()?,
            limit_s: v.get("limit_s")?.as_u64()?,
        })
    }
}

pub(super) fn now_ms() -> i64 {
    spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0
}

fn run_unit(runner: &Command, limit: Duration, directory: &Path) -> Result<Run, GateFailure> {
    use std::os::unix::process::ExitStatusExt as _;
    if stopped() {
        return Err(GateFailure::Aborted {
            reason: STOPPED.to_string(),
            log: String::new(),
        });
    }
    let unit = unit_name(directory);
    let limit_s = limit.as_secs().max(1);
    let mut run = UnitRun {
        unit: unit.clone(),
        runner: None,
        started_ms: now_ms(),
        limit_s,
    };
    run.write(directory)?;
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
            "/usr/bin/env",
            "-i",
        ])
        .arg(runner.get_program())
        .args(runner.get_args())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| failed(&e))?;
    if !out.status.success() {
        return Err(GateFailure::Failed(format!(
            "systemd-run {unit}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    run.runner = unit_main(&unit);
    run.write(directory)?;
    wait_unit(&run, directory)?;
    Ok(Run {
        status: ExitStatus::from_raw(0),
        stdout: String::new(),
        stderr: String::new(),
    })
}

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
        let gone = !run
            .runner
            .as_ref()
            .is_some_and(spawn_host::process::ProcessId::alive)
            && !unit_main(&run.unit).is_some_and(|r| r.alive());
        if gone {
            std::thread::sleep(Duration::from_millis(300));
            if status.exists() {
                return Ok(());
            }
            if !directory.exists() {
                return Err(GateFailure::Reaped);
            }
            stop_unit(&run.unit);
            if now_ms().saturating_sub(run.started_ms) >= limit_ms.saturating_sub(1000) {
                return Err(GateFailure::Timeout);
            }
            return Err(GateFailure::HostFault {
                scenario: "gate".to_string(),
                on: "runner".to_string(),
                runs: "no status".to_string(),
                reason: format!(
                    "the gate's runner ({}) ended without writing the gate's status: a reboot, an OOM kill or a stop from outside",
                    run.unit
                ),
                tree: None,
                log: std::fs::read_to_string(directory.join("stdout")).unwrap_or_default(),
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// --- Runner & Single Pass ---

pub(super) fn status_from(text: &str) -> Option<ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    match text.trim().parse::<i32>().ok()? {
        c @ 0..=128 => Some(ExitStatus::from_raw(c << 8)),
        c @ 129..=192 => Some(ExitStatus::from_raw(c - 128)),
        _ => None,
    }
}

fn env_file(env: &[(String, String)]) -> Result<String, String> {
    let mut text = String::new();
    for (name, value) in env {
        let valid = name
            .chars()
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            && name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric());
        if !valid {
            return Err(format!(
                "the gate's environment names {name:?}, no shell name"
            ));
        }
        if name.starts_with("spawn_runner_") {
            return Err(format!(
                "the gate's environment names {name:?}, one of the runner's own names"
            ));
        }
        let _ = writeln!(text, "{name}='{}'", value.replace('\'', "'\\''"));
    }
    Ok(text)
}

fn outcome(directory: &Path, ran: &Run) -> Run {
    let read = |n: &str| std::fs::read_to_string(directory.join(n)).unwrap_or_default();
    match std::fs::read_to_string(directory.join("status"))
        .ok()
        .as_deref()
        .and_then(status_from)
    {
        Some(status) => Run {
            status,
            stdout: read("stdout"),
            stderr: read("stderr"),
        },
        None => Run {
            status: ran.status,
            stdout: read("stdout"),
            stderr: format!(
                "{}{}gate runner: the gate's status was not written ({})\n",
                read("stderr"),
                ran.stderr,
                ran.status
            ),
        },
    }
}

fn run_scoped_gate(
    runner: &Command,
    spec: &crate::envelope::GateScopeSpec,
    limit: Duration,
    directory: &Path,
    own: &Path,
) -> Result<Run, GateFailure> {
    let cmd = crate::envelope::gate_scope_command(spec, runner);
    let ran = run_bounded(cmd, limit, own);
    let oom = crate::envelope::inspect_and_reset_scope(
        &spec.manager_cg,
        &spec.slice,
        &spec.scope,
        spec.limits.max,
    );
    let ran = ran?;
    let out = outcome(directory, &ran);
    if let Some(fact) = oom {
        let log = format!("{}{}", out.stdout, out.stderr);
        return Err(GateFailure::MemoryLimit {
            scope: fact.scope,
            memory_high: spec.limits.high,
            memory_max: fact.memory_max,
            oom_kills: fact.oom_kills,
            memory_peak: fact.memory_peak,
            log,
        });
    }
    Ok(out)
}

fn run_gate(
    command: &Command,
    env: &[(String, String)],
    limit: Duration,
    directory: &Path,
) -> Result<Run, GateFailure> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let write = |name: &str, text: &str| -> Result<(), GateFailure> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(name))
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .map_err(|e| failed(&e))
    };
    write(
        "env",
        &env_file(env).map_err(|reason| GateFailure::Aborted {
            reason,
            log: String::new(),
        })?,
    )?;
    write("run.sh", RUNNER)?;
    let own = directory.join("runner");
    std::fs::create_dir(&own).map_err(|e| failed(&e))?;
    let mut runner = Command::new("/bin/sh");
    runner
        .arg(directory.join("run.sh"))
        .arg(directory)
        .arg(command.get_program())
        .args(command.get_args())
        .env_clear();
    if let Some(spec) = crate::integrate::judging::gate_scope() {
        return run_scoped_gate(&runner, &spec, limit, directory, &own);
    }
    let ran = if crate::integrate::judging::units() {
        run_unit(&runner, limit, directory)?
    } else {
        run_bounded(runner, limit, &own)?
    };
    Ok(outcome(directory, &ran))
}

fn adopt_gate(directory: &Path) -> Result<Run, GateFailure> {
    use std::os::unix::process::ExitStatusExt as _;
    let run = UnitRun::read(directory).ok_or_else(|| {
        GateFailure::Failed(format!(
            "the adopted gate in {} names no unit",
            directory.display()
        ))
    })?;
    wait_unit(&run, directory)?;
    Ok(outcome(
        directory,
        &Run {
            status: ExitStatus::from_raw(0),
            stdout: String::new(),
            stderr: String::new(),
        },
    ))
}

fn run_once(
    host: &GateHost<'_>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    limit: Duration,
    adopted: Option<PathBuf>,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    let floor = env_value(env, "SPAWN_GATE_MIN_FREE_GB")
        .map_or(Some(DEFAULT_MIN_FREE_GB), |t| t.parse::<u64>().ok());
    let tmpdir = PathBuf::from(env_value(env, "TMPDIR").unwrap_or("/tmp"));
    let short = |path: &Path, log: &str, why: &str| -> Option<GateFailure> {
        let min_gb = floor?;
        let space = (host.disk_space)(path)?;
        disk_room_short(space.free_kb, space.total_kb, min_gb).then(|| GateFailure::NoRoom {
            short: Shortfall::Disk {
                free_kb: space.free_kb,
                min_gb,
                tmpdir: path.display().to_string(),
            },
            log: format!(
                "{log}! integrate: {why}; measured {} KiB free in {}, under SPAWN_GATE_MIN_FREE_GB={min_gb}\n",
                space.free_kb,
                path.display()
            ),
        })
    };
    let adopting = adopted.is_some();
    let directory = match adopted.map_or_else(
        || PrivateDirectory::create_in(host.parent),
        |p| Ok(PrivateDirectory::adopt(p)),
    ) {
        Ok(d) => d,
        Err(e) => {
            return Err(short(
                host.parent,
                "",
                &format!("cannot create the gate's private directory: {e}"),
            )
            .unwrap_or_else(|| failed(&e)));
        }
    };
    let verdict_path = directory.path().join("verdict");
    let mut cmd = Command::new("sh");
    cmd.args([req.gate.as_os_str(), req.repo.as_os_str()])
        .args([req.base, req.candidate])
        .arg(req.scenarios);
    if let Some(s) = req.scenario {
        cmd.arg(s);
    }
    let mut gate_env = env.to_vec();
    gate_env.push((
        "SPAWN_GATE_VERDICT".to_string(),
        verdict_path.to_string_lossy().into_owned(),
    ));
    let run = if adopting {
        adopt_gate(directory.path())
    } else {
        run_gate(&cmd, &gate_env, limit, directory.path())
    };
    if let Some(bc) = std::fs::read_to_string(&verdict_path)
        .ok()
        .as_deref()
        .and_then(seen_base_check)
    {
        *seen = Some(bc);
    }
    let run = match run {
        Ok(r) => r,
        Err(GateFailure::Failed(e)) => {
            return Err(short(
                host.parent,
                "",
                &format!("cannot run the gate in its private directory: {e}"),
            )
            .unwrap_or(GateFailure::Failed(e)));
        }
        Err(other) => return Err(other),
    };
    let verdict = std::fs::read_to_string(&verdict_path).ok();
    match decide(&run, verdict.as_deref()) {
        Err(GateFailure::Aborted { reason, log }) if run.status.code() == Some(NO_ROOM_EXIT) => {
            if let Some(fact) = run
                .stdout
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .and_then(no_room)
            {
                return Err(GateFailure::NoRoom { short: fact, log });
            }
            Err(short(
                &tmpdir,
                &log,
                "the gate exited 5 with no readable no-room fact",
            )
            .unwrap_or(GateFailure::Aborted { reason, log }))
        }
        other => other,
    }
}

// --- Load Guard & Public Entry Points ---

fn with_jobs_cap(env: &[(String, String)], cap: usize) -> Vec<(String, String)> {
    let cap = cap.max(1);
    let cap_str = cap.to_string();
    let (mut out, mut saw) = (Vec::with_capacity(env.len() + 1), false);
    for (k, v) in env {
        if k == "SPAWN_GATE_JOBS" {
            out.push((k.clone(), whole(v).map_or(cap, |c| c.min(cap)).to_string()));
            saw = true;
        } else if k == "SPAWN_GATE_HOST_JOBS" && whole(v).is_some_and(|n| n > cap) {
            out.push((k.clone(), cap_str.clone()));
        } else {
            out.push((k.clone(), v.clone()));
        }
    }
    if !saw {
        out.push(("SPAWN_GATE_JOBS".to_string(), cap_str));
    }
    out
}

fn preflight_load(host: &GateHost<'_>, deadline: Instant) -> Result<Option<f64>, GateFailure> {
    let (mut cur, mut attempt) = ((host.load_1m)(), 0_usize);
    while host.policy.is_high(cur) && attempt < host.policy.max_backoff_attempts {
        check_stop_or_halt()?;
        let wait = Duration::from_millis(
            host.policy
                .backoff_ms
                .saturating_mul(1_u64 << attempt.min(10))
                .min(15_000),
        );
        if wait.is_zero()
            || deadline.saturating_duration_since(Instant::now()) <= wait.saturating_mul(2)
        {
            break;
        }
        (host.sleep)(wait);
        attempt += 1;
        cur = (host.load_1m)();
    }
    Ok(cur)
}

fn retry_rejected_under_load(
    host: &GateHost<'_>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    deadline: Instant,
    mut first: Verdict,
    load_after: Option<f64>,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    let first_tests = extract_failing_tests(&first.output);
    let first_timeout = has_load_timeout_signature(&first.reason, &first.output);
    let bounded_env = with_jobs_cap(env, 1);
    let first_scenario = failing_scenario_name(&first.reason);
    for attempt in 0..host.policy.max_load_retries {
        check_stop_or_halt()?;
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem < Duration::from_secs(1) {
            break;
        }
        let wait = Duration::from_millis(host.policy.backoff_ms);
        if !wait.is_zero() && rem > wait.saturating_mul(2) {
            (host.sleep)(wait);
        }
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() {
            break;
        }
        match run_once(host, req, &bounded_env, budget, None, seen) {
            Ok(mut retry) if retry.accepted => {
                if is_check_name(&first_scenario)
                    && !retry.flakes.iter().any(|i| i == &first_scenario)
                {
                    retry.flakes.push(first_scenario);
                }
                let _ = writeln!(
                    retry.output,
                    "! gate: initial rejection under high host load recovered on serial retry (SPAWN_GATE_JOBS=1, attempt {})",
                    attempt + 1
                );
                return Ok(retry);
            }
            Ok(retry) => {
                let load_retry = (host.load_1m)();
                let retry_tests = extract_failing_tests(&retry.output);
                let retry_timeout = has_load_timeout_signature(&retry.reason, &retry.output);
                let deterministic = !first_timeout
                    && !retry_timeout
                    && ((!first_tests.is_empty() && first_tests == retry_tests)
                        || (first_tests.is_empty()
                            && retry_tests.is_empty()
                            && (!host.policy.is_high(load_retry) || first.reason == retry.reason)));
                if deterministic {
                    return Ok(retry);
                }
                let load_induced = (first_timeout
                    || retry_timeout
                    || (!first_tests.is_empty()
                        && !retry_tests.is_empty()
                        && first_tests != retry_tests))
                    && (host.policy.is_high(load_after) || host.policy.is_high(load_retry));
                if load_induced {
                    let scenario = failing_scenario_name(&retry.reason);
                    let load_sensitive = if is_scenario_name(&scenario) {
                        vec![scenario.clone()]
                    } else {
                        Vec::new()
                    };
                    return Err(GateFailure::CannotJudge {
                        scenario,
                        log: format!(
                            "{}\n! gate: load-sensitive failure persisted across serial retry (load_1m after={load_after:?}, retry={load_retry:?}, high_load_threshold={:?}, threshold_scope=system_loadavg_online_cores)\n{}",
                            first.output.trim_end(),
                            host.policy.max_load,
                            retry.output
                        ),
                        load_sensitive,
                    });
                }
                first = retry;
            }
            Err(GateFailure::Timeout) if host.policy.is_high((host.load_1m)()) => {
                return Err(GateFailure::CannotJudge {
                    scenario: first_scenario,
                    log: first.output,
                    load_sensitive: Vec::new(),
                });
            }
            Err(other) => return Err(other),
        }
    }
    Ok(first)
}

pub(crate) fn validate_revision(parameter: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        Err(format!("gate {parameter} revision is empty or whitespace"))
    } else {
        Ok(())
    }
}

pub(crate) fn judge(
    req: &GateRequest<'_>,
    env: &[(String, String)],
    limit: Duration,
    host_load: &crate::config::GateLoadEnv,
) -> (Result<Verdict, GateFailure>, Option<String>) {
    let mut seen = None;
    let parent = crate::integrate::judging::directory().unwrap_or_else(std::env::temp_dir);
    let judged = judge_in(
        &parent,
        &measured_disk_space,
        req,
        env,
        limit,
        host_load,
        &mut seen,
    );
    (judged, seen)
}

pub(super) fn judge_with_load(
    host: &GateHost<'_>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    limit: Duration,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    for (p, v) in [("base", req.base), ("candidate", req.candidate)] {
        validate_revision(p, v).map_err(GateFailure::Parameter)?;
    }
    let deadline = Instant::now() + limit;
    let adopted = crate::integrate::judging::take_adopted();
    let adopting = adopted.is_some();
    let (load_before, run_env) = if adopting {
        (None, env.to_vec())
    } else {
        let sampled = preflight_load(host, deadline)?;
        let effective = if host.policy.is_high(sampled) {
            with_jobs_cap(env, 1)
        } else if let (Some(lim), Some(l1)) = (host.policy.max_load, sampled) {
            let shared = on_shared_server(env);
            Cpu::from_env(|n| env_value(env, n).map(str::to_string), host_cores())
                .ok()
                .map(|cpu| {
                    (
                        cpu.jobs_under_load(shared, 1, l1, lim),
                        cpu.jobs_for(shared, 1),
                    )
                })
                .filter(|(scaled, base)| scaled < base)
                .map_or_else(|| env.to_vec(), |(scaled, _)| with_jobs_cap(env, scaled))
        } else {
            env.to_vec()
        };
        (sampled, effective)
    };
    let rem = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1));
    let outcome = run_once(host, req, &run_env, rem, adopted, seen);
    let load_after = (host.load_1m)();
    let under_high = host.policy.is_high(load_before) || host.policy.is_high(load_after);
    match outcome {
        Ok(v) if !v.accepted && under_high && !adopting && host.policy.max_load_retries > 0 => {
            retry_rejected_under_load(host, req, env, deadline, v, load_after, seen)
        }
        Err(GateFailure::Timeout) if under_high && !adopting => Err(GateFailure::CannotJudge {
            scenario: "gate".to_string(),
            log: format!(
                "gate timed out under elevated host load (load_1m before={load_before:?}, after={load_after:?})"
            ),
            load_sensitive: Vec::new(),
        }),
        other => other,
    }
}

pub(super) fn judge_in(
    parent: &Path,
    disk_space: &dyn Fn(&Path) -> Option<DiskSpaceKb>,
    req: &GateRequest<'_>,
    env: &[(String, String)],
    limit: Duration,
    host_load: &crate::config::GateLoadEnv,
    seen: &mut Option<String>,
) -> Result<Verdict, GateFailure> {
    let policy = LoadPolicy::from_env(
        |n| {
            env_value(env, n)
                .map(str::to_string)
                .or_else(|| host_load.get(n).map(str::to_string))
        },
        load_domain_cores(),
    );
    let host = GateHost {
        parent,
        disk_space,
        load_1m: &measured_load_1m,
        sleep: &std::thread::sleep,
        policy,
    };
    judge_with_load(&host, req, env, limit, seen)
}
