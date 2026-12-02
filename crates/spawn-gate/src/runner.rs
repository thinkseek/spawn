//! Gate evaluation state machine: strict binary trust lives in the
//! `gate.sh` launcher; this module owns the typed transition matrix —
//! red-before-green task validation with 3-of-3 candidate stability,
//! uncached/cached objective base classification, check flake/confirm
//! rules, numbered-objective third-run voting, and exit-code routing to
//! v1 facts (`CannotJudge` exit 6, `NoRoom` exit 5, `HostFault` exit 6).

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use spawn_check::{Severity, audit_cargo_manifest, audit_crate_lint_attrs, audit_rust_tests};
use spawn_sandbox::{BwrapBackend, MountSpec, SandboxBackend, SandboxProfile};

use crate::protected::{ProtectedRules, check_protected_and_build};
use crate::verdict::{
    CannotJudgeFact, EXIT_BASE_DISAGREES, EXIT_HOST_FAULT, EXIT_NO_ROOM, GateFact, GateVerdict,
    HostFaultFact, NoRoomFact, VerdictKind, extract_metric_line,
};

/// Linux `O_NONBLOCK` is `0o4000` on every Linux architecture (the
/// asm-generic value shared by x86_64 and aarch64).
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4_000;
/// macOS/BSD `O_NONBLOCK` is `0x0004`.
#[cfg(not(target_os = "linux"))]
const O_NONBLOCK: i32 = 0o4;

/// Global sequence for unique ack directory names within one process.
static ACK_SEQ: AtomicU64 = AtomicU64::new(0);

/// Encode `bytes` as lowercase hex (the ack token is a SHA-256 digest).
fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Per-run dedicated startup acknowledgement channel.
///
/// A private `0700` directory holds a FIFO; its absolute path and a unique
/// 64-hex token are passed to the dash wrapper as argv elements `$2`/`$3`
/// (the scenario path is `$1`). The wrapper preflights the scenario as a
/// non-symlink readable regular file and opens it on FD 3 BEFORE opening the
/// FIFO and writing the token, so an ack proves the trusted wrapper reached
/// and opened the scenario. The token never travels over stdout/stderr. A
/// reader thread polls the non-blocking read end and forwards the exact
/// token over an mpsc channel. Dropping the ack signals the reader to stop,
/// joins it, and removes the private directory (FIFO included).
pub struct StartupAck {
    /// Private `0700` directory bind-mounted into the sandbox at the same path.
    dir: PathBuf,
    /// FIFO inside [`Self::dir`].
    fifo: PathBuf,
    /// Unique token the wrapper must write.
    token: String,
    /// Receiver for the reader thread's decoded message.
    rx: mpsc::Receiver<Result<String, String>>,
    /// Stop flag polled by the reader loop.
    stop: Arc<AtomicBool>,
    /// Reader thread handle joined on drop.
    reader: Option<JoinHandle<()>>,
}

impl StartupAck {
    /// Create the private ack directory, FIFO, token and reader thread.
    ///
    /// # Errors
    ///
    /// Returns a human-readable infrastructure error when the private
    /// directory or FIFO cannot be created/verified or the reader thread
    /// cannot be spawned.
    pub fn start() -> Result<Self, String> {
        #[cfg(unix)]
        {
            Self::start_unix()
        }
        #[cfg(not(unix))]
        {
            Err("startup acknowledgement FIFO requires a Unix platform".to_string())
        }
    }

    /// The unique token the wrapper must write to the FIFO.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Absolute path of the ack FIFO passed as wrapper `$2`.
    #[must_use]
    pub fn fifo_path(&self) -> &Path {
        &self.fifo
    }

    /// Wait for the reader thread's ack message with `timeout`.
    ///
    /// # Errors
    ///
    /// Returns the reader's decode error, a timeout, or channel disconnect.
    pub fn wait_for_token(&self, timeout: Duration) -> Result<String, String> {
        match self.rx.recv_timeout(timeout) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err("timed out waiting for the startup ack token".to_string())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("startup ack reader channel closed before a token arrived".to_string())
            }
        }
    }

    #[cfg(unix)]
    fn start_unix() -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        use std::os::unix::fs::FileTypeExt;

        let seq = ACK_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let material = format!("spawn-gate-ack-v1|{now_ns}|{}|{seq}", std::process::id());
        let mut hasher = Sha256::new();
        hasher.update(material.as_bytes());
        let token = hex_lower(&hasher.finalize());

        let dir = std::env::temp_dir().join(format!(
            "spawn-gate-ack-{}-{seq}-{}",
            std::process::id(),
            &token[..16]
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|err| format!("create startup ack dir {}: {err}", dir.display()))?;
        let fifo = dir.join("ack.fifo");
        let mkfifo = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .map_err(|err| format!("run mkfifo for {}: {err}", fifo.display()))?;
        if !mkfifo.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(format!(
                "mkfifo failed for {}: status {mkfifo}",
                fifo.display()
            ));
        }
        let metadata = std::fs::symlink_metadata(&fifo)
            .map_err(|err| format!("stat ack fifo {}: {err}", fifo.display()))?;
        if !metadata.file_type().is_fifo() {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(format!("ack path {} is not a FIFO", fifo.display()));
        }

        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = Arc::clone(&stop);
        let reader_fifo = fifo.clone();
        let reader = thread::Builder::new()
            .name("spawn-gate-ack-reader".to_string())
            .spawn(move || ack_reader_loop(reader_fifo, tx, reader_stop))
            .map_err(|err| format!("spawn startup ack reader thread: {err}"))?;

        Ok(Self {
            dir,
            fifo,
            token,
            rx,
            stop,
            reader: Some(reader),
        })
    }
}

impl Drop for StartupAck {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Reader loop for the ack FIFO: reads one byte at a time until `\n` or EOF,
/// enforces a 128-byte cap, and forwards exactly one terminal message.
///
/// The handles are owned because the loop runs on a detached `'static`
/// thread; taking references would require scoped threads and would change
/// the join/timeout ownership in [`StartupAck::drop`].
#[cfg(unix)]
#[allow(clippy::needless_pass_by_value)]
fn ack_reader_loop(fifo: PathBuf, tx: mpsc::Sender<Result<String, String>>, stop: Arc<AtomicBool>) {
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(&fifo)
    {
        Ok(file) => file,
        Err(err) => {
            let _ = tx.send(Err(format!("open ack fifo read end: {err}")));
            return;
        }
    };
    let mut token = Vec::with_capacity(64);
    let mut byte = [0u8; 1];
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match file.read(&mut byte) {
            Ok(0) => {
                if token.is_empty() {
                    // On some kernels (observed on the N252 5.4 BSK kernel) a
                    // FIFO opened O_RDONLY|O_NONBLOCK with no writer yet
                    // returns EOF (0) instead of EAGAIN. The read end stays
                    // usable once the wrapper opens the write end later (the
                    // nested bwrap startup can take hundreds of milliseconds),
                    // so an empty EOF is a transient "no writer yet" condition:
                    // keep polling until the stop flag or a real token.
                    thread::sleep(Duration::from_millis(5));
                } else {
                    // Bytes (without a trailing newline) followed by writer
                    // closure: deliver what was accumulated.
                    let _ = tx.send(Ok(String::from_utf8_lossy(&token).into_owned()));
                    return;
                }
            }
            Ok(_n) => {
                // The buffer is exactly one byte, so `_n` is 1 whenever a
                // byte was read.
                if byte[0] == b'\n' {
                    let _ = tx.send(Ok(String::from_utf8_lossy(&token).into_owned()));
                    return;
                }
                token.push(byte[0]);
                if token.len() > 128 {
                    let _ = tx.send(Err("startup ack token exceeds 128 bytes".to_string()));
                    return;
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = tx.send(Err(format!("read ack fifo: {err}")));
                return;
            }
        }
    }
}

/// Dash/POSIX wrapper used when a [`StartupAck`] is attached.
///
/// argv coordinates: `$1` = absolute scenario path, `$2` = ack FIFO path,
/// `$3` = per-run token. The scenario is preflighted as a non-symlink
/// readable regular file and opened on FD 3 BEFORE the ack FIFO is opened
/// and the token written; only after the ack is flushed does the wrapper
/// `exec sh "$1"` the scenario.
const ACK_WRAPPER: &str = r#"set -u
spawn_gate_scenario=$1
spawn_gate_ack_fifo=$2
spawn_gate_ack_token=$3
if [ -L "$spawn_gate_scenario" ] || [ ! -f "$spawn_gate_scenario" ] || [ ! -r "$spawn_gate_scenario" ]; then
    echo "spawn-gate: scenario is not a readable regular file: $spawn_gate_scenario" >&2
    exit 126
fi
exec 3<"$spawn_gate_scenario" || { echo "spawn-gate: cannot open scenario for reading: $spawn_gate_scenario" >&2; exit 126; }
exec 4>"$spawn_gate_ack_fifo" || { echo "spawn-gate: cannot open startup ack fifo: $spawn_gate_ack_fifo" >&2; exit 126; }
printf '%s\n' "$spawn_gate_ack_token" >&4
exec 4>&-
exec sh "$spawn_gate_scenario"
"#;

/// Tree being evaluated by a scenario invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunTree {
    /// Baseline landed commit.
    Base,
    /// Candidate commit under test.
    Candidate,
}

/// Scenario classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScenarioKind {
    /// Target objective scenario being landed (must fail on base, pass 3/3 on candidate).
    Task,
    /// Invariant `check-*.sh` scenario (candidate-first, flake retry, base confirm).
    Check,
    /// Previously landed objective regression (base-first classification,
    /// two candidate runs, base confirmation, optional third candidate run).
    Objective,
}

/// Header pragmas parsed from scenario comments (`# rsi: ratchet`, `# rsi: task-only`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScenarioHeader {
    /// Marked `# rsi: ratchet`.
    pub ratchet: bool,
    /// Marked `# rsi: task-only`.
    pub task_only: bool,
}

impl ScenarioHeader {
    /// Parse scenario directive comments from script content.
    pub fn parse(content: &str) -> Self {
        let mut header = Self::default();
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed == "# rsi: ratchet" {
                header.ratchet = true;
            } else if trimmed == "# rsi: task-only" {
                header.task_only = true;
            }
        }
        header
    }
}

/// Cached baseline classification for an objective scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseCacheResult {
    /// Baseline passed (solved objective or passing check).
    Solved,
    /// Baseline failed with exit 1 twice (unsolved objective — skipped during regression).
    Unsolved,
}

/// Scenario registered for regression or task validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioSpec {
    /// File basename (e.g., `001.sh`, `check-tests.sh`).
    pub name: String,
    /// Role in this gate run.
    pub kind: ScenarioKind,
    /// Header directives.
    pub header: ScenarioHeader,
    /// Whether the scenario is currently owner-quarantined.
    pub quarantined: bool,
}

/// Single execution result returned by a [`ScenarioExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Process exit code.
    pub exit_code: i32,
    /// Standard output captured.
    pub stdout: String,
    /// Standard error captured.
    pub stderr: String,
    /// Elapsed milliseconds.
    pub duration_ms: u64,
}

/// Pluggable executor running a named scenario against [`RunTree::Base`] or [`RunTree::Candidate`].
pub trait ScenarioExecutor {
    /// Execute `scenario` on `tree`, returning `Err` only for executor infrastructure errors.
    fn run(&mut self, tree: RunTree, scenario: &str) -> Result<RunOutcome, String>;
}

/// Validate that `name` is a single safe scenario basename: non-empty, no
/// NUL byte, no `/` separator, and not `.` or `..`. The name is joined onto
/// the read-only controller scenarios directory and passed to the launcher
/// as a separate argv element, so no shell interpolation of the name occurs.
pub fn validate_scenario_basename(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("scenario name is empty".to_string());
    }
    if name.contains('\0') {
        return Err("scenario name contains a NUL byte".to_string());
    }
    if name.contains('/') || name == "." || name == ".." {
        return Err(format!(
            "scenario name must be a single basename without path separators: `{name}`"
        ));
    }
    Ok(())
}

/// Build the sandbox profile for one scenario invocation.
///
/// The tree (`base_dir` or `candidate_dir`) is the read-write bind and
/// `--chdir` target, exactly as in [`SandboxProfile::gate_scenario`]. The
/// controller `scenarios_dir` is additionally bound read-only at the same
/// absolute path (appended after the profile's private `/tmp` tmpfs and the
/// tree bind, so the RoBind stacks over the tmpfs when the scenarios dir
/// lives under `/tmp`). The command is a `sh -c` wrapper that execs the
/// scenario by its absolute path under `scenarios_dir`; the candidate tree
/// therefore cannot spoof or replace the scenario script.
///
/// When `ack` is `Some`, the wrapper additionally receives the ack FIFO path
/// and token as `$2`/`$3`, acknowledges only after opening the scenario on
/// FD 3, and the private ack directory is appended as a read-write bind at
/// its absolute path (last mount, so it stacks over any `/tmp` tmpfs). When
/// `ack` is `None` the wrapper is the plain `exec sh "$1"` form used by
/// profile-level unit tests.
///
/// # Errors
///
/// Returns an error when `name` is not a safe basename or the underlying
/// [`SandboxProfile::gate_scenario`] validation rejects a host path.
pub fn build_scenario_profile(
    tree: &Path,
    scenarios_dir: &Path,
    host_home: &Path,
    approved_toolchain_paths: &[PathBuf],
    pg_socket: Option<&Path>,
    name: &str,
    ack: Option<&StartupAck>,
) -> Result<SandboxProfile, String> {
    validate_scenario_basename(name)?;
    let scenario_path = scenarios_dir.join(name);
    // The scenario path travels as `$1` (a distinct argv element), never
    // interpolated into the script; the ack coordinates are `$2`/`$3`.
    let (wrapper, ack_args): (String, Vec<String>) = match ack {
        Some(ack) => (
            ACK_WRAPPER.to_string(),
            vec![
                ack.fifo_path().to_string_lossy().into_owned(),
                ack.token().to_string(),
            ],
        ),
        None => ("exec sh \"$1\"".to_string(), Vec::new()),
    };
    let mut command = vec![
        "sh".to_string(),
        "-c".to_string(),
        wrapper,
        "spawn-gate-start".to_string(),
        scenario_path.to_string_lossy().into_owned(),
    ];
    command.extend(ack_args);
    let mut profile = SandboxProfile::gate_scenario(
        tree,
        host_home,
        approved_toolchain_paths,
        pg_socket,
        None,
        command,
    )
    .map_err(|err| format!("sandbox profile for scenario `{name}`: {err}"))?;
    profile.mounts.push(MountSpec::RoBind {
        src: scenarios_dir.to_path_buf(),
        dst: scenarios_dir.to_path_buf(),
    });
    if let Some(ack) = ack {
        profile.mounts.push(MountSpec::RwBind {
            src: ack.dir.clone(),
            dst: ack.dir.clone(),
        });
    }
    Ok(profile)
}

/// Host process executor using `spawn-sandbox` [`BwrapBackend`] plans.
#[derive(Debug, Clone)]
pub struct ProcessExecutor {
    /// Baseline tree directory (the sandbox read-write bind root).
    pub base_dir: PathBuf,
    /// Candidate tree directory (the sandbox read-write bind root).
    pub candidate_dir: PathBuf,
    /// Read-only controller scenarios directory; scenario scripts run from
    /// here by absolute path and are bound read-only at the same path.
    pub scenarios_dir: PathBuf,
    /// Optional test Postgres socket path exposed to scenarios.
    pub pg_socket: Option<PathBuf>,
    /// Host home root shielded by a private tmpfs inside the profile.
    pub host_home: PathBuf,
    /// Approved read-only toolchain paths bind-mounted into the sandbox.
    pub approved_toolchain_paths: Vec<PathBuf>,
    /// Backend planner.
    pub backend: BwrapBackend,
}

impl ScenarioExecutor for ProcessExecutor {
    fn run(&mut self, tree: RunTree, scenario: &str) -> Result<RunOutcome, String> {
        validate_scenario_basename(scenario)?;
        let root = match tree {
            RunTree::Base => &self.base_dir,
            RunTree::Candidate => &self.candidate_dir,
        };
        // The dedicated ack channel is created before the profile so its FIFO
        // path/token can be passed to the wrapper and its directory bound in.
        let ack = StartupAck::start()?;
        // The profile carries the workdir as the bwrap `--chdir` target and
        // the tree as the read-write bind; the launcher never calls
        // `Command::current_dir`, so the sandbox and the parent cannot drift.
        let profile = build_scenario_profile(
            root,
            &self.scenarios_dir,
            &self.host_home,
            &self.approved_toolchain_paths,
            self.pg_socket.as_deref(),
            scenario,
            Some(&ack),
        )?;
        let plan = self
            .backend
            .plan(&profile)
            .map_err(|err| format!("sandbox plan for scenario `{scenario}`: {err}"))?;
        let prepared = plan
            .prepare_launch()
            .map_err(|err| format!("sandbox launch preparation for `{scenario}`: {err}"))?;
        let start = Instant::now();
        let output = prepared
            .output()
            .map_err(|err| format!("spawn scenario `{scenario}`: {err}"))?;
        let duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        // The wrapper writes the exact token only after successfully opening
        // the scenario on FD 3 and opening the FIFO. The token is forwarded by
        // the reader thread; by the time the child has exited the message is
        // normally already buffered, so the timeout only bounds a stalled
        // reader or a wrapper that never reached the ack.
        match ack.wait_for_token(Duration::from_secs(5)) {
            Ok(received) if received == ack.token() => {}
            Ok(other) => {
                return Err(format!(
                    "sandbox_never_started: startup ack token mismatch for scenario `{scenario}` \
                     (expected {} hex chars, received {} bytes); stderr tail: {}",
                    ack.token().len(),
                    other.len(),
                    stderr_tail(&stderr)
                ));
            }
            Err(reason) => {
                return Err(format!(
                    "sandbox_never_started: no valid startup ack for scenario `{scenario}` \
                     ({reason}); the trusted wrapper did not open the scenario and ack FIFO; \
                     stderr tail: {}",
                    stderr_tail(&stderr)
                ));
            }
        }
        Ok(RunOutcome {
            exit_code: output.status.code().unwrap_or(128),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr,
            duration_ms,
        })
    }
}

/// Return the last at most 400 characters of `stderr` for launch-fault
/// diagnostics without embedding an unbounded scenario log in the error.
fn stderr_tail(stderr: &str) -> String {
    let mut chars = stderr.chars().collect::<Vec<_>>();
    if chars.len() > 400 {
        chars.drain(0..chars.len() - 400);
    }
    chars.into_iter().collect()
}

/// Complete input bundle for [`run_gate`].
#[derive(Debug, Clone)]
pub struct GateRequest {
    /// Baseline commit SHA.
    pub base_commit: String,
    /// Candidate commit SHA.
    pub candidate_commit: String,
    /// Contents of `rsi/scenarios/protected` (None means missing file -> fail closed).
    pub protected_rules_text: Option<String>,
    /// Changed repository paths between base and candidate.
    pub changed_paths: Vec<String>,
    /// Candidate Cargo manifests `(path, toml_text, is_new_crate)` to validate.
    pub cargo_manifests: Vec<(String, String, bool)>,
    /// Candidate Rust source diffs `(path, rust_text, is_crate_root)` for `spawn-check`.
    pub rust_sources: Vec<(String, String, bool)>,
    /// Optional task scenario being evaluated (red-before-green + 3-of-3).
    pub task_scenario: Option<ScenarioSpec>,
    /// Ordered regression scenarios (`check-*` and objectives).
    pub regression_scenarios: Vec<ScenarioSpec>,
    /// Cached baseline outcomes keyed by the FULL v2 cache key
    /// ([`crate::cache::BaseCacheKey::compute_v2`] hex), never by scenario
    /// name alone. Lookup goes through [`GateRequest::base_cache_keys`]:
    /// `base_cache_keys[name]` gives the key and `base_cached[key]` the
    /// disposition, so changed scenario bytes or any fingerprint dimension
    /// produce a different key and miss the cache (Codex R2 finding 12).
    pub base_cached: BTreeMap<String, BaseCacheResult>,
    /// Scenario name -> its computed full 64-hex v2 base-cache key. An
    /// objective name absent from this map has no identity-bound cache hit
    /// and runs the uncached base classification.
    pub base_cache_keys: BTreeMap<String, String>,
    /// Optional recovered `SPAWN_GATE_BASE_CHECK` name carried on every fact.
    pub base_check: Option<String>,
}

/// Outcome of [`run_gate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateOutcome {
    /// Optional typed v1 fact (`None` on `EXIT_BASE_DISAGREES`, matching `gate.sh`).
    pub fact: Option<GateFact>,
    /// Gate process exit status (`0`, `4`, `5`, or `6`).
    pub exit_code: i32,
    /// Formatted `| ...` gate log lines.
    pub log_lines: Vec<String>,
}

/// Run the full deterministic gate state machine on `req`.
///
/// Phase ordering mirrors `scripts/rsi/gate.sh` (`phase_start base` followed
/// by `phase_start candidate`): every uncached baseline job — the task's
/// pinned base matrix and each objective's base classification — executes
/// BEFORE any candidate execution. Check scenarios have no baseline-phase
/// run in the typed model; their single base confirmation stays inside the
/// candidate pair flow (the shell runs that base job as candidate run 3/4).
pub fn run_gate(req: &GateRequest, exec: &mut dyn ScenarioExecutor) -> GateOutcome {
    let mut log_lines = Vec::new();
    if let Err(outcome) = run_static_checks(req, &mut log_lines) {
        return *outcome;
    }

    let baseline = match run_baseline_phase(req, exec, &mut log_lines) {
        Ok(plan) => plan,
        Err(outcome) => return *outcome,
    };

    // The task's candidate 3-of-3 is the first candidate-phase work, exactly
    // as gate.sh runs the task job before the check/objective candidate jobs.
    let metric = if let Some(task) = &req.task_scenario {
        match verify_task_candidate_3_of_3(req, &task.name, exec, &mut log_lines) {
            Ok(metric) => metric,
            Err(outcome) => return *outcome,
        }
    } else {
        None
    };

    let summary = match run_candidate_phase(req, &baseline, exec, &mut log_lines) {
        Ok(summary) => summary,
        Err(outcome) => return *outcome,
    };

    let verdict = GateVerdict {
        v: 1,
        verdict: VerdictKind::Accepted,
        reason: None,
        metric,
        flakes: summary.flakes,
        passed: summary.passed,
        reused: summary.reused,
        validator_defects: Vec::new(),
        quarantined: baseline.quarantined,
        base_check: req.base_check.clone(),
        main_red_scenarios: Vec::new(),
        base: req.base_commit.clone(),
        candidate: req.candidate_commit.clone(),
    };
    let fact = GateFact::Verdict(verdict);
    log_lines.push(fact.to_json_line());
    GateOutcome {
        fact: Some(fact),
        exit_code: 0,
        log_lines,
    }
}

fn reject_outcome(
    req: &GateRequest,
    reason: String,
    mut log_lines: Vec<String>,
) -> Box<GateOutcome> {
    log_lines.push(format!("| verdict rejected {reason}"));
    let verdict = GateVerdict {
        v: 1,
        verdict: VerdictKind::Rejected,
        reason: Some(reason),
        metric: None,
        flakes: Vec::new(),
        passed: Vec::new(),
        reused: Vec::new(),
        validator_defects: Vec::new(),
        quarantined: Vec::new(),
        base_check: req.base_check.clone(),
        main_red_scenarios: Vec::new(),
        base: req.base_commit.clone(),
        candidate: req.candidate_commit.clone(),
    };
    let fact = GateFact::Verdict(verdict);
    log_lines.push(fact.to_json_line());
    Box::new(GateOutcome {
        fact: Some(fact),
        exit_code: 0,
        log_lines,
    })
}

fn run_static_checks(
    req: &GateRequest,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let Some(protected_text) = &req.protected_rules_text else {
        return Err(reject_outcome(
            req,
            "the scenarios directory has no protected list".to_string(),
            std::mem::take(log_lines),
        ));
    };

    let rules = ProtectedRules::parse(protected_text);
    let path_refs: Vec<&str> = req.changed_paths.iter().map(String::as_str).collect();
    match check_protected_and_build(&rules, &path_refs) {
        Ok(Some(violation)) => {
            log_lines.push(format!(
                "| {}: {}",
                violation.reason,
                violation.paths.join(" ")
            ));
            return Err(reject_outcome(
                req,
                violation.reason,
                std::mem::take(log_lines),
            ));
        }
        Ok(None) => {}
        Err(err) => {
            log_lines.push(format!("| {err}"));
            return Err(reject_outcome(
                req,
                "a changed path holds a newline".to_string(),
                std::mem::take(log_lines),
            ));
        }
    }

    for (path, toml_src, is_new) in &req.cargo_manifests {
        let diags = audit_cargo_manifest(path, toml_src, *is_new);
        if let Some(first) = diags.iter().find(|d| d.severity == Severity::Error) {
            log_lines.push(format!(
                "| spawn-check {path}:{}: {}",
                first.line, first.message
            ));
            return Err(reject_outcome(
                req,
                format!("static check failed ({path}): {}", first.message),
                std::mem::take(log_lines),
            ));
        }
    }

    for (path, rust_src, is_root) in &req.rust_sources {
        for diag in audit_rust_tests(path, rust_src)
            .into_iter()
            .chain(audit_crate_lint_attrs(path, rust_src, *is_root))
        {
            if diag.severity == Severity::Error {
                log_lines.push(format!(
                    "| spawn-check {path}:{}: {}",
                    diag.line, diag.message
                ));
                return Err(reject_outcome(
                    req,
                    format!(
                        "static check failed ({path}:{}): {}",
                        diag.line, diag.message
                    ),
                    std::mem::take(log_lines),
                ));
            }
        }
    }

    Ok(())
}

/// One regression scenario's baseline-phase disposition.
struct RegressionBaseline {
    /// The scenario spec in plan order.
    spec: ScenarioSpec,
    /// Objective baseline disposition resolved during the baseline phase.
    /// `None` for Check/Task-kind scenarios, whose base confirmation runs
    /// inside the candidate pair flow.
    objective_base: Option<BaseCacheResult>,
}

/// Ordered baseline-phase plan consumed by the candidate phase.
struct BaselinePlan {
    /// Regression entries that survived the ratchet/task-only/quarantine
    /// filters and carry their objective base disposition.
    regressions: Vec<RegressionBaseline>,
    /// Quarantined scenario names collected during the baseline phase.
    quarantined: Vec<String>,
}

/// Identity-bound cache lookup (Codex R2 finding 12): `base_cache_keys`
/// maps the scenario name to its computed full 64-hex v2 key and
/// `base_cached` is keyed by that hex string. A legacy name-keyed entry
/// (or a missing key map entry) never matches and forces a fresh base
/// classification, so changed scenario bytes or any fingerprint dimension
/// cannot reuse a stale result.
fn cached_base_result(req: &GateRequest, name: &str) -> Option<BaseCacheResult> {
    let key = req.base_cache_keys.get(name)?;
    req.base_cached.get(key).copied()
}

/// Baseline phase (`gate.sh` base jobs, all before the candidate phase):
/// the task's pinned base matrix first, then each non-ratchet,
/// non-task-only, non-quarantined regression in declaration order.
/// Objectives resolve their full-key cached disposition or run
/// [`classify_objective_base`]; Check scenarios defer their base
/// confirmation to the candidate flow.
fn run_baseline_phase(
    req: &GateRequest,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<BaselinePlan, Box<GateOutcome>> {
    if let Some(task) = &req.task_scenario {
        verify_task_base(req, &task.name, exec, log_lines)?;
    }

    let mut plan = BaselinePlan {
        regressions: Vec::with_capacity(req.regression_scenarios.len()),
        quarantined: Vec::new(),
    };
    for spec in &req.regression_scenarios {
        if spec.header.ratchet || spec.header.task_only {
            continue;
        }
        if spec.quarantined {
            plan.quarantined.push(spec.name.clone());
            continue;
        }

        let objective_base = if spec.kind == ScenarioKind::Objective {
            let disposition = match cached_base_result(req, &spec.name) {
                Some(result) => {
                    let key = req
                        .base_cache_keys
                        .get(&spec.name)
                        .map_or("?", String::as_str);
                    match result {
                        BaseCacheResult::Unsolved => log_lines.push(format!(
                            "| {}: base cache key {key} records it unsolved (red on main): reused, no candidate run",
                            spec.name
                        )),
                        BaseCacheResult::Solved => log_lines.push(format!(
                            "| {}: base cache key {key} records it solved: candidate regression flow",
                            spec.name
                        )),
                    }
                    result
                }
                None => match classify_objective_base(req, &spec.name, exec, log_lines)? {
                    BaseClassification::Unsolved => {
                        log_lines.push(format!(
                            "| {}: the base exited 1 on two runs that agree: unsolved on the base; not a regression",
                            spec.name
                        ));
                        BaseCacheResult::Unsolved
                    }
                    BaseClassification::Solved => BaseCacheResult::Solved,
                },
            };
            Some(disposition)
        } else {
            None
        };

        plan.regressions.push(RegressionBaseline {
            spec: spec.clone(),
            objective_base,
        });
    }
    Ok(plan)
}

/// Task base matrix (`gate.sh` task flow + exit-code contract):
///
/// - exit `0` on the base: the task's scenario already passes on main — an
///   exact `Rejected` verdict with reason `scenario already passes on the
///   base` (the spawn-cli `SOLVED_ON_BASE` exact-equality consumer), not a
///   host fault;
/// - exit `6`: the scenario says the host cannot judge it -> `CannotJudge`
///   fact, exit 6;
/// - exit `5`: no room -> `NoRoom` fact, exit 5;
/// - exit `1`: the expected base failure; a second base run must agree with
///   exit 1 before the candidate 3-of-3;
/// - `1` then `0`: base self-disagreement -> exit 4 with no fact and the
///   preserved `exited 1, then 0 on the base` log phrase;
/// - `1` then `5`/`6`/other: route the second code to NoRoom/CannotJudge/
///   HostFault;
/// - any other first code (`2`, `127`, ...): HostFault.
fn verify_task_base(
    req: &GateRequest,
    name: &str,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let base_1 = scenario_run(
        exec,
        RunTree::Base,
        name,
        "base",
        Some("base"),
        "err",
        req,
        log_lines,
    )?;
    match base_1.exit_code {
        0 => {
            return Err(reject_outcome(
                req,
                "scenario already passes on the base".to_string(),
                std::mem::take(log_lines),
            ));
        }
        6 => {
            return Err(cannot_judge_outcome(
                req,
                name,
                "6",
                "the task scenario reported it cannot be judged on the base",
                std::mem::take(log_lines),
            ));
        }
        5 => {
            return Err(no_room_outcome(
                req,
                name,
                "5",
                "the task scenario reported no room on the base",
                std::mem::take(log_lines),
            ));
        }
        1 => {}
        other => {
            return Err(host_fault_outcome(
                req,
                name,
                "base",
                Some("base"),
                &other.to_string(),
                format!("{name} exited {other} on the base (expected 1): a host or harness fault"),
                None,
                Vec::new(),
                std::mem::take(log_lines),
            ));
        }
    }

    let base_2 = scenario_run(
        exec,
        RunTree::Base,
        name,
        "base",
        Some("base"),
        "1,err",
        req,
        log_lines,
    )?;
    match base_2.exit_code {
        1 => Ok(()),
        0 => Err(base_disagrees_outcome(
            name,
            base_2.duration_ms,
            std::mem::take(log_lines),
        )),
        5 => Err(no_room_outcome(
            req,
            name,
            "1,5",
            "the second base run reported no room",
            std::mem::take(log_lines),
        )),
        6 => Err(cannot_judge_outcome(
            req,
            name,
            "1,6",
            "the second base run reported it cannot be judged",
            std::mem::take(log_lines),
        )),
        other => Err(host_fault_outcome(
            req,
            name,
            "base",
            Some("base"),
            &format!("1,{other}"),
            format!("{name} exited 1, then {other} on the base: a host or harness fault"),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )),
    }
}

fn verify_task_candidate_3_of_3(
    req: &GateRequest,
    name: &str,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<Option<String>, Box<GateOutcome>> {
    let mut metric = None;
    let mut codes = Vec::with_capacity(3);
    for attempt in 1..=3 {
        let cand = scenario_run(
            exec,
            RunTree::Candidate,
            name,
            "sandbox",
            Some("candidate"),
            "err",
            req,
            log_lines,
        )?;
        codes.push(cand.exit_code);
        if attempt == 1 {
            metric = extract_metric_line(&cand.stdout);
        }
        if cand.exit_code == 6 {
            // gate.sh's candidate printer answers `cannot_judge <task>
            // "$printed_status"` with the result file's literal status, so
            // the runs label is exactly "6" on whichever attempt produced
            // it; the 3-of-3 loop stops at the first non-pass (Codex R2
            // finding 11).
            return Err(cannot_judge_outcome(
                req,
                name,
                "6",
                "the task scenario reported it cannot be judged on a candidate run",
                std::mem::take(log_lines),
            ));
        }
        if cand.exit_code != 0 {
            let runs_str = codes
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let reason = if attempt > 1 {
                format!(
                    "scenario is unstable on the candidate ({runs_str}): it must pass 3 of 3 runs before it lands"
                )
            } else {
                "scenario fails on the candidate".to_string()
            };
            return Err(reject_outcome(req, reason, std::mem::take(log_lines)));
        }
    }
    Ok(metric)
}

struct RegressionSummary {
    passed: Vec<String>,
    reused: Vec<String>,
    flakes: Vec<String>,
}

/// Classification of an uncached objective's base-first runs.
enum BaseClassification {
    /// Base passed (exit 0): the objective is solved and the candidate flow runs.
    Solved,
    /// Base failed exit 1 twice: the objective is unsolved on main -> reuse/skip.
    Unsolved,
}

/// Candidate phase (`gate.sh` candidate jobs after the whole base phase):
/// walk the baseline plan in order. Objective entries carry their base
/// disposition — `Unsolved` is reused with zero candidate calls; `Solved`
/// enters the objective candidate matrix. Check/Task entries run the
/// check-style candidate flow with its own single base confirmation.
fn run_candidate_phase(
    req: &GateRequest,
    plan: &BaselinePlan,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<RegressionSummary, Box<GateOutcome>> {
    let mut passed = Vec::new();
    let mut reused = Vec::new();
    let mut flakes = Vec::new();

    for entry in &plan.regressions {
        let spec = &entry.spec;
        match spec.kind {
            ScenarioKind::Check | ScenarioKind::Task => {
                run_check_candidate(req, spec, exec, log_lines, &mut passed, &mut flakes)?;
            }
            ScenarioKind::Objective => match entry.objective_base {
                Some(BaseCacheResult::Unsolved) => {
                    reused.push(spec.name.clone());
                }
                Some(BaseCacheResult::Solved) => {
                    run_objective_candidate(req, spec, exec, log_lines, &mut passed)?;
                }
                None => {
                    return Err(host_fault_outcome(
                        req,
                        &spec.name,
                        "base",
                        Some("base"),
                        "missing",
                        format!(
                            "internal gate state error: objective {} reached the candidate phase without a baseline disposition",
                            spec.name
                        ),
                        None,
                        Vec::new(),
                        std::mem::take(log_lines),
                    ));
                }
            },
        }
    }

    Ok(RegressionSummary {
        passed,
        reused,
        flakes,
    })
}

/// Base-first classification for an uncached numbered objective
/// (`gate.sh` `base_job`): one exit 0 means solved; exit 1 triggers a
/// confirming second run; exit 6/5/other on the first run route to facts.
fn classify_objective_base(
    req: &GateRequest,
    name: &str,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<BaseClassification, Box<GateOutcome>> {
    let first = scenario_run(
        exec,
        RunTree::Base,
        name,
        "base",
        Some("base"),
        "err",
        req,
        log_lines,
    )?;
    match first.exit_code {
        0 => Ok(BaseClassification::Solved),
        1 => {
            let second = scenario_run(
                exec,
                RunTree::Base,
                name,
                "base",
                Some("base"),
                "1,err",
                req,
                log_lines,
            )?;
            match second.exit_code {
                1 => Ok(BaseClassification::Unsolved),
                0 => Err(base_disagrees_outcome(
                    name,
                    second.duration_ms,
                    std::mem::take(log_lines),
                )),
                5 => Err(no_room_outcome(
                    req,
                    name,
                    "1,5",
                    "the confirming base run reported no room",
                    std::mem::take(log_lines),
                )),
                6 => Err(cannot_judge_outcome(
                    req,
                    name,
                    "1,6",
                    "the confirming base run reported it cannot be judged",
                    std::mem::take(log_lines),
                )),
                other => Err(host_fault_outcome(
                    req,
                    name,
                    "base",
                    Some("base"),
                    &format!("1,{other}"),
                    format!(
                        "{name} exited 1, then {other} on the base before any candidate code ran: a host or harness fault, not a verdict on the candidate"
                    ),
                    None,
                    Vec::new(),
                    std::mem::take(log_lines),
                )),
            }
        }
        5 => Err(no_room_outcome(
            req,
            name,
            "5",
            "the base run reported no room",
            std::mem::take(log_lines),
        )),
        6 => Err(cannot_judge_outcome(
            req,
            name,
            "6",
            "the base run reported it cannot be judged",
            std::mem::take(log_lines),
        )),
        other => Err(host_fault_outcome(
            req,
            name,
            "base",
            Some("base"),
            &other.to_string(),
            format!(
                "{name} exited {other} on the base before any candidate code ran: a host or harness fault, not a verdict on the candidate"
            ),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )),
    }
}

/// Check scenario candidate flow: one pass -> passed; `1,0` -> flake and
/// passed (the preserved check flake rule, no base confirmation); `1,1` ->
/// one base confirmation whose code decides rejection / validator defect /
/// host fact; any non-1 candidate code routes through the exit-code router.
#[allow(clippy::too_many_lines)]
fn run_check_candidate(
    req: &GateRequest,
    spec: &ScenarioSpec,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
    passed: &mut Vec<String>,
    flakes: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let name = spec.name.as_str();
    let first = scenario_run(
        exec,
        RunTree::Candidate,
        name,
        "sandbox",
        Some("candidate"),
        "err",
        req,
        log_lines,
    )?;
    match first.exit_code {
        0 => {
            passed.push(spec.name.clone());
            return Ok(());
        }
        5 => {
            return Err(no_room_outcome(
                req,
                name,
                "5",
                "the first candidate run reported no room",
                std::mem::take(log_lines),
            ));
        }
        6 => {
            return Err(cannot_judge_outcome(
                req,
                name,
                "6",
                "the first candidate run reported it cannot be judged",
                std::mem::take(log_lines),
            ));
        }
        1 => {}
        other => {
            return Err(route_non_vote_code(
                req,
                name,
                "candidate",
                Some("candidate"),
                &other.to_string(),
                other,
                "on the candidate (first run)",
                std::mem::take(log_lines),
            ));
        }
    }

    let second = scenario_run(
        exec,
        RunTree::Candidate,
        name,
        "sandbox",
        Some("candidate"),
        "1,err",
        req,
        log_lines,
    )?;
    match second.exit_code {
        0 => {
            log_lines.push(format!(
                "| {name} failed once (1) and passed again on the candidate: a flake, not a regression"
            ));
            flakes.push(spec.name.clone());
            passed.push(spec.name.clone());
            return Ok(());
        }
        5 => {
            return Err(no_room_outcome(
                req,
                name,
                "1,5",
                "the second candidate run reported no room",
                std::mem::take(log_lines),
            ));
        }
        6 => {
            return Err(cannot_judge_outcome(
                req,
                name,
                "1,6",
                "the second candidate run reported it cannot be judged",
                std::mem::take(log_lines),
            ));
        }
        1 => {}
        other => {
            return Err(route_non_vote_code(
                req,
                name,
                "candidate",
                Some("candidate"),
                &format!("1,{other}"),
                other,
                "on the candidate (second run)",
                std::mem::take(log_lines),
            ));
        }
    }

    // Candidate pair 1,1: confirm against the base before any verdict.
    let base = scenario_run(
        exec,
        RunTree::Base,
        name,
        "candidate and base",
        None,
        "1,1,err",
        req,
        log_lines,
    )?;
    confirm_base_after_pair(req, name, "1,1", base.exit_code, log_lines)
}

/// Numbered objective candidate flow after the base was classified solved
/// (uncached base-first `0`, or a cached full-key `Solved` entry).
///
/// - first run `0` -> passed;
/// - first run non-1 code -> exit-code router (never a quiet rejection);
/// - pair `1,0` -> the late double-base matrix ([`objective_late_base`]):
///   b3 runs the base once; b3 `1` is a validator defect labelled `1,0,1`;
///   b3 `0` triggers the confirming b4; b4 `1` is the late `0,1` defect
///   labelled `1,0,0,1` with NO third candidate run; b4 `5/6/other` route
///   with labels `1,0,0,X`; two base passes unlock the decisive third
///   candidate run: `0` -> unstable `CannotJudge` runs `1,0,0`; `1` ->
///   two-of-three `Rejected` `(1,0,1)`; `5/6/other` -> routed facts;
/// - pair `1,1` -> the same double-base matrix with prefix `1,1`; a final
///   base pass is the exact two-vote regression rejection, a late base
///   `0,1` is the defect labelled `1,1,0,1`.
#[allow(clippy::too_many_lines)]
fn run_objective_candidate(
    req: &GateRequest,
    spec: &ScenarioSpec,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
    passed: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let name = spec.name.as_str();
    let first = scenario_run(
        exec,
        RunTree::Candidate,
        name,
        "sandbox",
        Some("candidate"),
        "err",
        req,
        log_lines,
    )?;
    match first.exit_code {
        0 => {
            passed.push(spec.name.clone());
            return Ok(());
        }
        5 => {
            return Err(no_room_outcome(
                req,
                name,
                "5",
                "the first candidate run reported no room",
                std::mem::take(log_lines),
            ));
        }
        6 => {
            return Err(cannot_judge_outcome(
                req,
                name,
                "6",
                "the first candidate run reported it cannot be judged",
                std::mem::take(log_lines),
            ));
        }
        1 => {}
        other => {
            return Err(route_non_vote_code(
                req,
                name,
                "candidate",
                Some("candidate"),
                &other.to_string(),
                other,
                "on the candidate (first run)",
                std::mem::take(log_lines),
            ));
        }
    }

    let second = scenario_run(
        exec,
        RunTree::Candidate,
        name,
        "sandbox",
        Some("candidate"),
        "1,err",
        req,
        log_lines,
    )?;
    match second.exit_code {
        0 => {
            // Candidate codes so far: 1,0 (`failed == 1` in gate.sh). The
            // late base matrix runs b3 and, on a pass, the confirming b4;
            // only two agreeing base passes unlock the decisive third
            // candidate run. A late base `0,1` is a validator defect with
            // the full chronological label and NO third candidate run.
            confirm_objective_10_late_base(req, spec, exec, log_lines)
        }
        1 => {
            // Candidate pair 1,1 (`failed == 2`): the same late double-base
            // matrix, but no third candidate run is ever unlocked; a final
            // base pass is the two-vote regression rejection.
            confirm_objective_11_late_base(req, spec, exec, log_lines)
        }
        5 => Err(no_room_outcome(
            req,
            name,
            "1,5",
            "the second candidate run reported no room",
            std::mem::take(log_lines),
        )),
        6 => Err(cannot_judge_outcome(
            req,
            name,
            "1,6",
            "the second candidate run reported it cannot be judged",
            std::mem::take(log_lines),
        )),
        other => Err(route_non_vote_code(
            req,
            name,
            "candidate",
            Some("candidate"),
            &format!("1,{other}"),
            other,
            "on the candidate (second run)",
            std::mem::take(log_lines),
        )),
    }
}

/// Late base confirmation matrix shared by numbered-objective candidate
/// pairs (`gate.sh` `candidate_job` objective block, base runs 3 and 4).
///
/// `candidate_prefix` is the compact candidate code sequence already seen
/// (`"1,0"` or `"1,1"`). The base runs once (`b3`): a non-zero code is
/// terminal with the full chronological label `<prefix>,<code>` (for
/// example `1,0,1` or `1,1,5`). A first base pass is confirmed by a second
/// base run (`b4`); its code extends the label (`<prefix>,0,<b4>`), so a
/// late `0,1` is the validator defect `1,0,0,1` / `1,1,0,1`. Returns
/// `Ok(())` only when BOTH late base runs exit 0; every other outcome is
/// already a terminal `GateOutcome` error.
fn objective_late_base(
    req: &GateRequest,
    name: &str,
    candidate_prefix: &str,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let b3 = scenario_run(
        exec,
        RunTree::Base,
        name,
        "candidate and base",
        None,
        &format!("{candidate_prefix},err"),
        req,
        log_lines,
    )?;
    match b3.exit_code {
        0 => {
            let b4 = scenario_run(
                exec,
                RunTree::Base,
                name,
                "candidate and base",
                None,
                &format!("{candidate_prefix},base0,err"),
                req,
                log_lines,
            )?;
            match b4.exit_code {
                0 => Ok(()),
                1 => Err(validator_defect_outcome(
                    req,
                    name,
                    &format!("{candidate_prefix},0,1"),
                    std::mem::take(log_lines),
                )),
                5 => Err(no_room_outcome(
                    req,
                    name,
                    &format!("{candidate_prefix},0,5"),
                    "the second late base confirmation run reported no room",
                    std::mem::take(log_lines),
                )),
                6 => Err(cannot_judge_outcome(
                    req,
                    name,
                    &format!("{candidate_prefix},0,6"),
                    "the second late base confirmation run reported it cannot be judged",
                    std::mem::take(log_lines),
                )),
                other => Err(host_fault_outcome(
                    req,
                    name,
                    "candidate and base",
                    None,
                    &format!("{candidate_prefix},0,{other}"),
                    format!(
                        "{name} candidate codes {candidate_prefix} and its late base runs exited 0 then {other}: a host or harness fault, not a verdict on the candidate"
                    ),
                    None,
                    Vec::new(),
                    std::mem::take(log_lines),
                )),
            }
        }
        1 => Err(validator_defect_outcome(
            req,
            name,
            &format!("{candidate_prefix},1"),
            std::mem::take(log_lines),
        )),
        5 => Err(no_room_outcome(
            req,
            name,
            &format!("{candidate_prefix},5"),
            "the late base confirmation run reported no room",
            std::mem::take(log_lines),
        )),
        6 => Err(cannot_judge_outcome(
            req,
            name,
            &format!("{candidate_prefix},6"),
            "the late base confirmation run reported it cannot be judged",
            std::mem::take(log_lines),
        )),
        other => Err(host_fault_outcome(
            req,
            name,
            "candidate and base",
            None,
            &format!("{candidate_prefix},{other}"),
            format!(
                "{name} candidate codes {candidate_prefix} and its late base confirmation exited {other}: a host or harness fault, not a verdict on the candidate"
            ),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )),
    }
}

/// Objective candidate pair `1,0`: after both late base runs pass, run the
/// decisive third candidate run (the second candidate run was a pass, so
/// gate.sh's `failed == 1` unlocks run 5). Its terminal arms preserve the
/// established compact labels `1,0,0` / `1,0,1` / `1,0,5` / `1,0,6` /
/// `1,0,<other>`.
fn confirm_objective_10_late_base(
    req: &GateRequest,
    spec: &ScenarioSpec,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let name = spec.name.as_str();
    objective_late_base(req, name, "1,0", exec, log_lines)?;

    let third = scenario_run(
        exec,
        RunTree::Candidate,
        name,
        "sandbox",
        Some("candidate"),
        "1,0,base0,base0,err",
        req,
        log_lines,
    )?;
    match third.exit_code {
        0 => Err(cannot_judge_outcome(
            req,
            name,
            "1,0,0",
            "unstable on the candidate: it failed one of three runs there and the base passes it (1,0,0)",
            std::mem::take(log_lines),
        )),
        1 => Err(reject_outcome(
            req,
            format!(
                "regression: {name} fails on the candidate: two of three candidate runs failed (1,0,1)"
            ),
            std::mem::take(log_lines),
        )),
        5 => Err(no_room_outcome(
            req,
            name,
            "1,0,5",
            "the third candidate run reported no room",
            std::mem::take(log_lines),
        )),
        6 => Err(cannot_judge_outcome(
            req,
            name,
            "1,0,6",
            "the third candidate run reported it cannot be judged",
            std::mem::take(log_lines),
        )),
        other => Err(host_fault_outcome(
            req,
            name,
            "candidate",
            Some("candidate"),
            &format!("1,0,{other}"),
            format!(
                "{name} third candidate run exited {other} after codes 1,0: a host or harness fault, not a verdict on the candidate"
            ),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )),
    }
}

/// Objective candidate pair `1,1`: after the late double-base matrix passes
/// (b3 and b4 both 0), the two exit-1 candidate votes are a regression with
/// the exact `regression: <name> fails on the candidate` sentinel; no third
/// candidate run exists for this pair (`failed == 2`).
fn confirm_objective_11_late_base(
    req: &GateRequest,
    spec: &ScenarioSpec,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let name = spec.name.as_str();
    objective_late_base(req, name, "1,1", exec, log_lines)?;
    Err(reject_outcome(
        req,
        format!("regression: {name} fails on the candidate"),
        std::mem::take(log_lines),
    ))
}

/// Route the Check candidate pair `1,1` base confirmation (`candidate_runs`
/// is `"1,1"`): base `0` is the regression rejection with the exact
/// `regression: <name> fails on the candidate` sentinel shape; base `1` is
/// a validator defect; `5/6/other` route to NoRoom/CannotJudge/HostFault
/// with the full chronological code sequence. This is the Check-only single
/// base confirmation; numbered objectives use [`objective_late_base`]'s
/// double-base matrix instead.
fn confirm_base_after_pair(
    req: &GateRequest,
    name: &str,
    candidate_runs: &str,
    base_code: i32,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let all_runs = format!("{candidate_runs},{base_code}");
    match base_code {
        0 => Err(reject_outcome(
            req,
            format!("regression: {name} fails on the candidate"),
            std::mem::take(log_lines),
        )),
        1 => Err(validator_defect_outcome(
            req,
            name,
            &all_runs,
            std::mem::take(log_lines),
        )),
        5 => Err(no_room_outcome(
            req,
            name,
            &all_runs,
            "the base confirmation run reported no room",
            std::mem::take(log_lines),
        )),
        6 => Err(cannot_judge_outcome(
            req,
            name,
            &all_runs,
            "the base confirmation run reported it cannot be judged",
            std::mem::take(log_lines),
        )),
        other => Err(host_fault_outcome(
            req,
            name,
            "candidate and base",
            None,
            &all_runs,
            format!(
                "{name} failed twice on the candidate ({candidate_runs}) and its base confirmation exited {other}: a host or harness fault, not a verdict on the candidate"
            ),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )),
    }
}

/// Map a non-`1` scenario exit code (a harness vote, never a candidate
/// failure verdict) to the contract fact: `5` -> NoRoom (exit 5), `6` ->
/// CannotJudge (exit 6), anything else (`2`, `127`, signal-mapped `128`, ...)
/// -> HostFault (exit 6).
#[allow(clippy::too_many_arguments)]
fn route_non_vote_code(
    req: &GateRequest,
    name: &str,
    on: &str,
    tree: Option<&str>,
    runs: &str,
    code: i32,
    phase: &str,
    log_lines: Vec<String>,
) -> Box<GateOutcome> {
    match code {
        5 => no_room_outcome(
            req,
            name,
            runs,
            &format!("exit 5 {phase}: no room to judge"),
            log_lines,
        ),
        6 => cannot_judge_outcome(
            req,
            name,
            runs,
            &format!("exit 6 {phase}: the scenario reported it cannot be judged"),
            log_lines,
        ),
        other => host_fault_outcome(
            req,
            name,
            on,
            tree,
            runs,
            format!(
                "{name} exited {other} {phase}: a harness/host code, not the scenario's exit-1 failure vote; no verdict on the candidate"
            ),
            None,
            Vec::new(),
            log_lines,
        ),
    }
}

/// Run one scenario through the pluggable executor, mapping infrastructure
/// errors to a [`HostFaultFact`]. An error string carrying the
/// `sandbox_never_started` sentinel (as [`ProcessExecutor`] emits when the
/// start marker is absent) is recorded with that evidence.
#[allow(clippy::too_many_arguments)]
fn scenario_run(
    exec: &mut dyn ScenarioExecutor,
    tree: RunTree,
    name: &str,
    on: &str,
    tree_field: Option<&str>,
    runs_label: &str,
    req: &GateRequest,
    log_lines: &mut Vec<String>,
) -> Result<RunOutcome, Box<GateOutcome>> {
    exec.run(tree, name).map_err(|err| {
        let evidence = if err.contains("sandbox_never_started") {
            Some("sandbox_never_started")
        } else {
            None
        };
        host_fault_outcome(
            req,
            name,
            on,
            tree_field,
            runs_label,
            err,
            evidence,
            Vec::new(),
            std::mem::take(log_lines),
        )
    })
}

/// Build the exit-4 base self-disagreement outcome (no fact), preserving
/// the exact log phrase the spawn-cli integrator and existing tests pin.
fn base_disagrees_outcome(
    name: &str,
    second_duration_ms: u64,
    mut log_lines: Vec<String>,
) -> Box<GateOutcome> {
    log_lines.push(format!(
        "| {name} exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts"
    ));
    log_lines.push(format!(
        "| stage gate aborted {second_duration_ms}ms base: {name} again (unsolved needs two runs that agree)"
    ));
    Box::new(GateOutcome {
        fact: None,
        exit_code: EXIT_BASE_DISAGREES,
        log_lines,
    })
}

/// Terminal `CannotJudge` fact (exit 6) carrying the recovered
/// `base_check` name when the gate ran with `SPAWN_GATE_BASE_CHECK`.
fn cannot_judge_outcome(
    req: &GateRequest,
    scenario: &str,
    runs: &str,
    detail: &str,
    mut log_lines: Vec<String>,
) -> Box<GateOutcome> {
    log_lines.push(format!(
        "| {scenario} cannot be judged here (runs {runs}): {detail}"
    ));
    let fact = GateFact::CannotJudge(CannotJudgeFact {
        v: 1,
        cannot_judge: true,
        scenario: scenario.to_string(),
        runs: runs.to_string(),
        load_sensitive: Vec::new(),
        base_check: req.base_check.clone(),
    });
    log_lines.push(fact.to_json_line());
    Box::new(GateOutcome {
        fact: Some(fact.clone()),
        exit_code: EXIT_HOST_FAULT,
        log_lines,
    })
}

/// Terminal `NoRoom` fact (exit 5) carrying the recovered `base_check` name.
fn no_room_outcome(
    req: &GateRequest,
    scenario: &str,
    runs: &str,
    detail: &str,
    mut log_lines: Vec<String>,
) -> Box<GateOutcome> {
    log_lines.push(format!("| no room for {scenario} (runs {runs}): {detail}"));
    let fact = GateFact::NoRoom(NoRoomFact {
        v: 1,
        no_room: true,
        check: None,
        free_kb: None,
        min_gb: None,
        tmpdir: None,
        waited_ms: None,
        budget: None,
        base_check: req.base_check.clone(),
    });
    log_lines.push(fact.to_json_line());
    Box::new(GateOutcome {
        fact: Some(fact.clone()),
        exit_code: EXIT_NO_ROOM,
        log_lines,
    })
}

/// Terminal validator-defect HostFault (exit 6): the scenario fails on the
/// candidate and on the base under the same conditions; the scenario is
/// named in `validator_defects`.
fn validator_defect_outcome(
    req: &GateRequest,
    scenario: &str,
    runs: &str,
    log_lines: Vec<String>,
) -> Box<GateOutcome> {
    host_fault_outcome(
        req,
        scenario,
        "candidate and base",
        None,
        runs,
        format!(
            "validator defect: {scenario} fails on the candidate and on the base, run now ({runs}): not a verdict on the candidate"
        ),
        Some("validator_defect"),
        vec![scenario.to_string()],
        log_lines,
    )
}

#[allow(clippy::too_many_arguments)]
fn host_fault_outcome(
    req: &GateRequest,
    scenario: &str,
    on: &str,
    tree: Option<&str>,
    runs: &str,
    reason: String,
    evidence: Option<&str>,
    validator_defects: Vec<String>,
    mut log_lines: Vec<String>,
) -> Box<GateOutcome> {
    log_lines.push(format!("| {reason}"));
    let fact = GateFact::HostFault(HostFaultFact {
        v: 1,
        host_fault: true,
        scenario: scenario.to_string(),
        on: on.to_string(),
        runs: runs.to_string(),
        reason,
        evidence: evidence.map(str::to_string),
        tree: tree.map(str::to_string),
        validator_defects,
        base_check: req.base_check.clone(),
        main_red_scenarios: Vec::new(),
        failures: Vec::new(),
        base: req.base_commit.clone(),
        candidate: req.candidate_commit.clone(),
    });
    log_lines.push(fact.to_json_line());
    Box::new(GateOutcome {
        fact: Some(fact),
        exit_code: EXIT_HOST_FAULT,
        log_lines,
    })
}
