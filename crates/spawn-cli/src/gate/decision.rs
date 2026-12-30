//! Gate verdict types, shortfall reporting, script/test name parsers, fact readers, and `decide`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use serde_json::Value;
use spawn_core::stage_progress::{AbGainRecord, GateStage, GateStageProgress};

use super::runner::Run;
use super::{BASE_DISAGREES_EXIT, HOST_FAULT_EXIT, NO_ROOM_EXIT};

pub(crate) const FACT_VERSION: u64 = 1;
pub(crate) const SANDBOX_NEVER_STARTED: &str = "sandbox_never_started";
pub(crate) const TEST_SERVER_NEVER_STARTED: &str = "test_server_never_started";
pub(crate) const VALIDATOR_DEFECT: &str = "validator_defect";
const CHECK_TESTS_REGRESSION: &str = "regression: check-tests.sh fails on the candidate";

// --- Shortfall & Spoken Duration ---

pub(crate) fn spoken_ms(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{}.{} min", ms / 60_000, (ms % 60_000) / 6_000)
    } else {
        format!("{}.{} s", ms / 1000, (ms % 1000) / 100)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Shortfall {
    Disk {
        free_kb: u64,
        min_gb: u64,
        tmpdir: String,
    },
    Memory {
        available_mb: u64,
        min_mb: u64,
    },
    Database {
        server: String,
        probe: String,
        error: String,
    },
    Slot {
        waited_ms: u64,
        budget: u64,
    },
}

impl Shortfall {
    pub(crate) fn check(&self) -> &'static str {
        match self {
            Self::Disk { .. } => "disk",
            Self::Memory { .. } => "memory",
            Self::Database { .. } => "database",
            Self::Slot { .. } => "host scenario slot",
        }
    }

    pub(crate) fn measured(&self) -> Value {
        match self {
            Self::Disk { free_kb, .. } => (*free_kb).into(),
            Self::Memory { available_mb, .. } => (*available_mb).into(),
            Self::Database { error, .. } => error.as_str().into(),
            Self::Slot { waited_ms, .. } => (*waited_ms).into(),
        }
    }

    pub(crate) fn threshold(&self) -> Value {
        match self {
            Self::Disk { min_gb, .. } => min_gb.saturating_mul(1_048_576).into(),
            Self::Memory { min_mb, .. } => (*min_mb).into(),
            Self::Database { probe, .. } => probe.as_str().into(),
            Self::Slot { budget, .. } => (*budget).into(),
        }
    }

    pub(crate) fn line(&self) -> String {
        match self {
            Self::Disk {
                free_kb,
                min_gb,
                tmpdir,
            } => format!(
                "disk: {free_kb} KiB free in {tmpdir} (TMPDIR), under SPAWN_GATE_MIN_FREE_GB={min_gb} ({} KiB)",
                min_gb.saturating_mul(1_048_576)
            ),
            Self::Memory {
                available_mb,
                min_mb,
            } => format!(
                "memory: {available_mb} MiB available (MemAvailable), under SPAWN_GATE_MIN_FREE_MEMORY_MB={min_mb}"
            ),
            Self::Database {
                server,
                probe,
                error,
            } => {
                format!("database: the test database ({server}) failed \"{probe}\": {error}")
            }
            Self::Slot { waited_ms, budget } => format!(
                "host scenario slot: waited {} for one of SPAWN_GATE_HOST_JOBS={budget}",
                spoken_ms(*waited_ms)
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoomFailure {
    Short { short: Shortfall, log: String },
    Bad(String),
}

// --- Verdict & GateFailure ---

#[derive(Debug, Clone, Default)]
pub(crate) struct Verdict {
    pub(crate) accepted: bool,
    pub(crate) reason: String,
    pub(crate) metric: Option<String>,
    pub(crate) flakes: Vec<String>,
    pub(crate) main_red_scenarios: Vec<String>,
    pub(crate) validator_defects: Vec<String>,
    pub(crate) quarantined: Vec<String>,
    pub(crate) passed: Vec<String>,
    pub(crate) reused: Vec<String>,
    pub(crate) verified_tests: Vec<String>,
    pub(crate) output: String,
    pub(crate) stage_progress: GateStageProgress,
    /// Cumulative native A/B gain records projected from an optional
    /// `ab_benchmarks` array in the gate verdict JSON (empty when absent).
    pub(crate) ab_benchmarks: Vec<AbGainRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedFailure {
    pub(crate) test: String,
    pub(crate) message: String,
}

#[derive(Debug)]
pub(crate) enum GateFailure {
    Timeout,
    Failed(String),
    Parameter(String),
    Aborted {
        reason: String,
        log: String,
    },
    NoRoom {
        short: Shortfall,
        log: String,
    },
    HostFault {
        scenario: String,
        on: String,
        runs: String,
        reason: String,
        tree: Option<SandboxTree>,
        log: String,
    },
    MemoryLimit {
        scope: String,
        memory_high: u64,
        memory_max: u64,
        oom_kills: u64,
        memory_peak: Option<u64>,
        log: String,
    },
    ValidatorDefect {
        scenario: String,
        runs: String,
        reason: String,
        defects: Vec<String>,
        log: String,
    },
    Reaped,
    MainRed {
        scenario: String,
        runs: String,
        failures: Vec<RedFailure>,
        log: String,
    },
    CannotJudge {
        scenario: String,
        log: String,
        load_sensitive: Vec<String>,
    },
    BaseDisagrees {
        scenario: String,
        setup_s: Option<u64>,
        log: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxTree {
    Candidate,
    Base,
    Gate,
}

impl SandboxTree {
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "candidate" => Some(Self::Candidate),
            "base" => Some(Self::Base),
            "gate" => Some(Self::Gate),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Candidate => "candidate",
            Self::Base => "base",
            Self::Gate => "gate",
        }
    }
}

pub(super) fn failed(error: &std::io::Error) -> GateFailure {
    GateFailure::Failed(error.to_string())
}

// --- Script & Test Name Parsing ---

pub(crate) fn is_check_name(name: &str) -> bool {
    name.strip_prefix("check-")
        .and_then(|r| r.strip_suffix(".sh"))
        .is_some_and(|s| !s.is_empty())
        && name.len() <= 100
        && !name.contains('/')
}

pub(super) fn is_scenario_name(name: &str) -> bool {
    name.strip_suffix(".sh").is_some_and(|s| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }) && name.len() <= 100
        && !is_check_name(name)
}

fn filtered_names(value: &Value, key: &str, keep: impl Fn(&str) -> bool) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|n| keep(n))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn script_names(value: &Value, key: &str) -> Vec<String> {
    filtered_names(value, key, |n| is_scenario_name(n) || is_check_name(n))
}

pub(crate) fn scenario_names(directory: &Path) -> Result<Vec<String>, String> {
    let entries = match std::fs::read_dir(directory) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read {}: {e}", directory.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| format!("read {}: {e}", directory.display()))?
            .path();
        if path.extension().and_then(|t| t.to_str()) == Some("sh")
            && let Some(name) = path.file_name()
        {
            names.push(name.to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

pub(crate) fn missing_script(
    gate: &Path,
    acceptance: &spawn_core::coord::Acceptance,
) -> Option<String> {
    let scripts = acceptance.gate_scripts();
    if !gate.is_dir() || scripts.iter().any(|s| gate.join(s).is_file()) {
        None
    } else {
        scripts.into_iter().next()
    }
}

fn verified_tests_of(value: &Value, output: &str) -> Vec<String> {
    let (mut seen, mut tests) = (BTreeSet::new(), Vec::new());
    let mut push = |raw: &str| {
        let t = raw.trim();
        let valid = !t.is_empty()
            && t.len() <= 240
            && t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'));
        if valid && seen.insert(t.to_string()) {
            tests.push(t.to_string());
        }
    };
    if let Some(arr) = value.get("verified_tests").and_then(Value::as_array) {
        for raw in arr.iter().filter_map(Value::as_str) {
            push(raw);
        }
        return tests;
    }
    for rest in output
        .lines()
        .filter_map(|l| l.strip_prefix("VERIFIED_TESTS "))
    {
        for tok in rest.split_whitespace() {
            push(tok);
        }
    }
    tests
}

pub(super) fn extract_failing_tests(output: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for line in output.lines() {
        let mut s = line.trim();
        while let Some(r) = s.strip_prefix("! ").or_else(|| s.strip_prefix("| ")) {
            s = r.trim_start();
        }
        let cand = if let Some(name) = s
            .strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... FAILED"))
        {
            Some(name)
        } else if let Some(rest) = s.strip_prefix("FAILED ") {
            let head = rest.split_once(": ").map_or(rest, |(n, _)| n);
            Some(
                head.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .trim_end_matches(':'),
            )
        } else if let Some((_, name)) = s.strip_prefix("not ok ").and_then(|r| r.split_once(" - "))
        {
            Some(name)
        } else {
            s.strip_prefix("✖ ")
        };
        if let Some(n) = cand.map(str::trim)
            && !n.is_empty()
            && n.len() <= 160
            && !names.iter().any(|x| x == n)
        {
            names.push(n.to_string());
        }
        if names.len() >= 8 {
            break;
        }
    }
    names
}

pub(super) fn has_load_timeout_signature(reason: &str, output: &str) -> bool {
    const MARKERS: &[&str] = &[
        "timed out",
        "timeout",
        "etimedout",
        "deadline exceeded",
        "busy bound",
        "resource temporarily unavailable",
        "cannot allocate memory",
    ];
    let has = |text: &str| {
        let low = text.to_ascii_lowercase();
        MARKERS.iter().any(|m| low.contains(m))
    };
    has(reason) || has(output)
}

pub(super) fn failing_scenario_name(reason: &str) -> String {
    for tok in reason.split_whitespace() {
        let c = tok.trim_matches(|ch: char| {
            matches!(
                ch,
                ':' | ',' | ';' | '.' | '(' | ')' | '[' | ']' | '"' | '\''
            )
        });
        if is_check_name(c) || is_scenario_name(c) {
            return c.to_string();
        }
    }
    if reason.contains("check-tests") {
        "check-tests.sh".to_string()
    } else {
        "gate".to_string()
    }
}

// --- Base Disagreement & Verdict Facts ---

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseDisagrees {
    pub(crate) scenario: String,
    pub(crate) setup_s: Option<u64>,
}

pub(super) fn base_disagrees(stdout: &str) -> Option<BaseDisagrees> {
    let mut lines: Vec<&str> = stdout.lines().collect();
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let mut setup_s = None;
    while let Some(line) = lines.last() {
        if line.starts_with("| base runs:") {
            lines.pop();
        } else if let Some(times) = line.strip_prefix("| gate time:") {
            setup_s = times.split_once("setup ").and_then(|(_, after)| {
                after
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            });
            lines.pop();
        } else {
            break;
        }
    }
    let (stage, exited) = (lines.pop()?, lines.pop()?);
    let name = exited
        .strip_prefix("| ")?
        .strip_suffix(": a harness error, not a verdict; the gate aborts")?
        .strip_suffix(" exited 1, then 0 on the base")?;
    if name.is_empty() || !name.chars().all(|c| !c.is_whitespace() && c != '|') {
        return None;
    }
    let (ms, rest) = stage
        .strip_prefix("| stage gate aborted ")?
        .split_once("ms ")?;
    if ms.is_empty() || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let staged = rest
        .strip_prefix("base: ")?
        .strip_suffix(" again (unsolved needs two runs that agree)")?;
    (staged == name).then(|| BaseDisagrees {
        scenario: name.to_string(),
        setup_s,
    })
}

fn single_line_fact(file: &str) -> Option<Value> {
    let line = file.trim();
    if line.contains('\n') {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    v.get("verdict").is_none().then_some(v)
}

pub(crate) fn seen_base_check(file: &str) -> Option<String> {
    let v: Value = serde_json::from_str(file.trim()).ok()?;
    v.get("base_check")
        .and_then(Value::as_str)
        .filter(|n| is_check_name(n))
        .map(str::to_string)
}

pub(super) fn no_room(file: &str) -> Option<Shortfall> {
    let v = single_line_fact(file)?;
    if v.get("no_room")?.as_bool() != Some(true) {
        return None;
    }
    if v.get("check").and_then(Value::as_str) == Some("host scenario slot") {
        return Some(Shortfall::Slot {
            waited_ms: v.get("waited_ms")?.as_u64()?,
            budget: v.get("budget")?.as_u64()?,
        });
    }
    let (free_kb, min_gb, tmpdir) = (
        v.get("free_kb")?.as_u64()?,
        v.get("min_gb")?.as_u64()?,
        v.get("tmpdir")?.as_str()?,
    );
    (!tmpdir.is_empty()).then(|| Shortfall::Disk {
        free_kb,
        min_gb,
        tmpdir: tmpdir.to_string(),
    })
}

fn host_fact(file: &str, log: String) -> Option<GateFailure> {
    let v = single_line_fact(file)?;
    let text = |k: &str| v.get(k)?.as_str().map(str::to_string);
    if v.get("host_fault").and_then(Value::as_bool) == Some(true) {
        let on = text("on")?;
        if on == "candidate and base" && text("evidence").as_deref() == Some(VALIDATOR_DEFECT) {
            let defects = script_names(&v, "validator_defects");
            if !defects.is_empty() {
                let scenario = text("scenario").filter(|s| !s.is_empty())?;
                return Some(GateFailure::ValidatorDefect {
                    scenario,
                    runs: text("runs").unwrap_or_default(),
                    reason: text("reason").unwrap_or_default(),
                    defects,
                    log,
                });
            }
        }
        if on == "main" {
            let scenario = text("scenario").filter(|n| is_check_name(n))?;
            let failures: Vec<RedFailure> = v
                .get("failures")?
                .as_array()?
                .iter()
                .filter_map(|f| {
                    let test_name = f.get("test")?.as_str()?.trim();
                    (!test_name.is_empty()).then(|| RedFailure {
                        test: test_name.to_string(),
                        message: f
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect();
            return (!failures.is_empty()).then(|| GateFailure::MainRed {
                scenario,
                runs: text("runs").unwrap_or_default(),
                failures,
                log,
            });
        }
        let scenario = text("scenario").filter(|s| !s.is_empty())?;
        let tree = text("tree").as_deref().and_then(SandboxTree::parse);
        let valid_on = on == "base"
            || on == "candidate and base"
            || (on == "sandbox"
                && text("evidence").as_deref() == Some(SANDBOX_NEVER_STARTED)
                && tree.is_some())
            || (on == "test server"
                && text("evidence").as_deref() == Some(TEST_SERVER_NEVER_STARTED)
                && matches!(tree, Some(SandboxTree::Gate | SandboxTree::Candidate)));
        return valid_on.then(|| GateFailure::HostFault {
            scenario,
            tree: tree.filter(|_| on == "sandbox" || on == "test server"),
            on,
            runs: text("runs").unwrap_or_default(),
            reason: text("reason").unwrap_or_default(),
            log,
        });
    }
    if v.get("cannot_judge").and_then(Value::as_bool) == Some(true) {
        let scenario = v.get("scenario")?.as_str()?;
        let ok =
            !scenario.is_empty() && !scenario.contains(|c: char| c.is_whitespace() || c == '|');
        let load_sensitive = v
            .get("load_sensitive")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.get("scenario")?.as_str())
                    .filter(|n| is_scenario_name(n))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if ok && scenario == "dependencies" {
            // A stale gate CARGO_HOME fails offline locked metadata with a
            // missing-crate download signature. The deployed shell gate turns
            // that into a bare dependencies cannot_judge, which the control
            // plane counts as a gate abort and halts the mission after three
            // strikes. Reclassify it here, from the captured log, as a base
            // host fault naming the exact crate so it routes to host-fault
            // bookkeeping and the operator refresh step instead.
            if let Some(gap) = cargo_offline_registry_gap(&log) {
                return Some(GateFailure::HostFault {
                    scenario: scenario.to_string(),
                    tree: None,
                    on: "base".to_string(),
                    runs: text("runs").unwrap_or_else(|| "1".to_string()),
                    reason: cargo_registry_gap_reason(&gap),
                    log,
                });
            }
        }
        return ok.then(|| GateFailure::CannotJudge {
            scenario: scenario.to_string(),
            log,
            load_sensitive,
        });
    }
    None
}

/// The crate/version pair extracted from a cargo offline download failure.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CargoRegistryGap {
    name: String,
    version: String,
}

/// Detect the cargo offline registry-drift signature in gate output and return
/// the first missing `name version` pair.
///
/// Reproduced with cargo 1.95 against a CARGO_HOME missing only the cached
/// `anstream` crate:
/// ```text
/// error: failed to download `anstream v1.0.0`
/// Caused by:
///   attempting to make an HTTP request, but --offline was specified
/// ```
/// Gate output prefixes every captured line with `| metadata: ` (and the
/// control plane prefixes stderr with `! `), so matching is line-oriented and
/// prefix-tolerant. The offline marker is required so an ordinary network or
/// parse failure keeps its original verdict.
fn valid_crate_and_version(name: &str, version: &str) -> Option<CargoRegistryGap> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || !version.chars().any(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(CargoRegistryGap {
        name: name.to_string(),
        version: version.trim_start_matches('v').to_string(),
    })
}

fn parse_offline_registry_gap_line(line: &str, candidate_mismatch: bool) -> Option<CargoRegistryGap> {
    if let Some(rest) = line.split("failed to download `").nth(1)
        && let Some(spec) = rest.split('`').next()
    {
        let mut parts = spec.split_whitespace();
        if let (Some(name), Some(version)) = (parts.next(), parts.next()) {
            return valid_crate_and_version(name, version);
        }
    }
    if let Some(rest) = line
        .split("failed to select a version for the requirement `")
        .nth(1)
        && let Some((req_spec, after_tick)) = rest.split_once('`')
    {
        let name = req_spec
            .split([' ', '=', '<', '>', '^', '~', ','])
            .next()
            .unwrap_or_default()
            .trim();
        if let Some(locked_rest) = after_tick.split("(locked to ").nth(1)
            && let Some(version) = locked_rest.split(')').next()
        {
            return valid_crate_and_version(name, version.trim());
        }
        if candidate_mismatch
            && let Some((_, req_ver)) = req_spec.split_once('=')
        {
            let version = req_ver.trim().trim_matches(['"', '\'', '^', '~', ' ']);
            return valid_crate_and_version(name, version);
        }
    }
    None
}

fn cargo_offline_registry_gap(log: &str) -> Option<CargoRegistryGap> {
    let offline = log.lines().any(|line| {
        line.contains("--offline was specified")
            || line.contains("you are in the offline mode")
            || line.contains("in offline mode")
            || line.contains("using offline mode (--offline)")
            || line.contains("CARGO_NET_OFFLINE")
    });
    if !offline {
        return None;
    }
    let candidate_mismatch = log
        .lines()
        .any(|line| line.contains("candidate versions found which didn't match"));
    log.lines()
        .find_map(|line| parse_offline_registry_gap_line(line, candidate_mismatch))
}

const REGISTRY_GAP_REASON_PREFIX: &str = "the gate cargo registry is missing ";

pub(crate) fn is_offline_registry_gap_reason(reason: &str) -> bool {
    reason.starts_with(REGISTRY_GAP_REASON_PREFIX)
}

pub(crate) fn is_offline_registry_gap_failure(failure: &GateFailure) -> bool {
    matches!(
        failure,
        GateFailure::HostFault { scenario, reason, .. }
            if scenario == "dependencies" && is_offline_registry_gap_reason(reason)
    )
}

/// Human-facing host-fault reason naming the missing crate and the refresh
/// remedy. The wording is part of the verdict contract tested by the ledger
/// and ops runbook.
fn cargo_registry_gap_reason(gap: &CargoRegistryGap) -> String {
    format!(
        "{REGISTRY_GAP_REASON_PREFIX}{} v{} required by the locked dependency graph \
         (cargo metadata --offline failed to download it); this is host toolchain registry \
         drift, not a verdict on the candidate - refresh the gate CARGO_HOME with \
         cargo fetch --locked for this source repo",
        gap.name, gap.version
    )
}

// --- Decide ---

/// Classify a rejected verdict's furthest stage from its reason and the
/// extracted failing test/check names. The gate fact carries no explicit stage
/// field, so the check vocabulary in the reason is the signal.
pub(crate) fn rejected_stage_progress(reason: &str, failing: &[String]) -> GateStageProgress {
    let haystack = format!("{reason} {}", failing.join(" ")).to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| haystack.contains(n));
    let reached = if has(&[
        "registry",
        "hygiene",
        "contract",
        "lease",
        "protected",
        "unregistered",
        "wild file",
        "whitespace",
        "trailer",
        "identity",
        "adr-013",
        "test env",
    ]) {
        GateStage::ContractHygiene {}
    } else if has(&[
        "check-docs",
        "code-health",
        "ratchet",
        "static audit",
        "markdown",
        "docs/",
    ]) {
        GateStage::StaticAudit {}
    } else if has(&[
        "clippy",
        "compile",
        "build",
        "rustc",
        "cargo ",
        "type error",
    ]) {
        GateStage::Build {}
    } else if has(&[
        "test-list",
        "test list",
        "list-tests",
        "no tests",
        "discover",
    ]) {
        GateStage::TestList {}
    } else if has(&["check-tests", "full regression", "regression suite"]) {
        GateStage::FullRegression {}
    } else if has(&["scenario", ".sh", "task"]) {
        GateStage::TaskScenario {}
    } else {
        GateStage::FullRegression {}
    };
    GateStageProgress {
        reached,
        failed_checks: failing.len().max(1),
    }
}

/// Parse the optional `ab_benchmarks` array from a gate verdict JSON line.
///
/// Missing or malformed entries are skipped (and an unparseable array yields an
/// empty vec) so older gate facts without the field stay 100% compatible.
pub(crate) fn parse_ab_benchmarks(value: &Value) -> Vec<AbGainRecord> {
    value
        .get("ab_benchmarks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| serde_json::from_value::<AbGainRecord>(item.clone()).ok())
        .collect()
}

pub(crate) fn decide(run: &Run, verdict: Option<&str>) -> Result<Verdict, GateFailure> {
    let record = |stdout: &str| {
        let mut out = stdout.to_string();
        for line in run.stderr.lines() {
            let _ = writeln!(out, "! {line}");
        }
        out
    };
    let aborted = |reason: String| GateFailure::Aborted {
        reason,
        log: record(&run.stdout),
    };
    if let Some(ver) = verdict
        .map(str::trim)
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v.get("v").cloned())
        .filter(|v| *v != serde_json::json!(FACT_VERSION))
    {
        return Err(aborted(format!(
            "the gate wrote a fact of version {ver}; this integrator reads version {FACT_VERSION} (and facts with none)"
        )));
    }
    match run.status.code() {
        Some(NO_ROOM_EXIT) if verdict.and_then(no_room).is_some() => {
            return Err(GateFailure::NoRoom {
                short: verdict.and_then(no_room).expect("checked"),
                log: record(&run.stdout),
            });
        }
        Some(BASE_DISAGREES_EXIT) if base_disagrees(&run.stdout).is_some() => {
            let f = base_disagrees(&run.stdout).expect("checked");
            return Err(GateFailure::BaseDisagrees {
                scenario: f.scenario,
                setup_s: f.setup_s,
                log: record(&run.stdout),
            });
        }
        Some(HOST_FAULT_EXIT) => {
            if let Some(fact) = verdict.and_then(|f| host_fact(f, record(&run.stdout))) {
                return Err(fact);
            }
        }
        _ => {}
    }
    if !run.status.success() {
        return Err(aborted(format!("the gate ended with {}", run.status)));
    }
    let line = verdict
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains('\n'))
        .ok_or_else(|| aborted("the gate wrote no verdict".to_string()))?;
    let val: Value =
        serde_json::from_str(line).map_err(|e| aborted(format!("gate verdict: {e}")))?;
    let text = |k: &str| val.get(k).and_then(Value::as_str).map(str::to_string);
    let accepted = match text("verdict").as_deref() {
        Some("accepted") => true,
        Some("rejected") => false,
        _ => return Err(aborted(format!("gate verdict: {line}"))),
    };
    let head = run
        .stdout
        .trim_end()
        .strip_suffix(line)
        .filter(|h| h.is_empty() || h.ends_with('\n'))
        .unwrap_or(&run.stdout);
    let mut output = record(head);
    let _ = writeln!(output, "{line}");
    let mut reason = text("reason").unwrap_or_else(|| "gate rejected the candidate".to_string());
    let failing = if accepted {
        Vec::new()
    } else {
        extract_failing_tests(&output)
    };
    if !accepted
        && reason.trim() != CHECK_TESTS_REGRESSION
        && !failing.is_empty()
        && !failing.iter().any(|t| reason.contains(t))
    {
        let _ = write!(reason, " (failing tests: {})", failing.join(", "));
    }
    let stage_progress = if accepted {
        GateStageProgress::accepted()
    } else {
        rejected_stage_progress(&reason, &failing)
    };
    Ok(Verdict {
        accepted,
        reason,
        metric: text("metric"),
        flakes: filtered_names(&val, "flakes", is_check_name),
        main_red_scenarios: filtered_names(&val, "main_red_scenarios", is_scenario_name),
        validator_defects: script_names(&val, "validator_defects"),
        quarantined: script_names(&val, "quarantined"),
        passed: script_names(&val, "passed"),
        reused: script_names(&val, "reused"),
        verified_tests: verified_tests_of(&val, &output),
        output,
        stage_progress,
        ab_benchmarks: parse_ab_benchmarks(&val),
    })
}

#[cfg(test)]
mod stage_progress_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn run(stdout: &str) -> Run {
        Run {
            status: std::process::ExitStatus::from_raw(0),
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[test]
    fn rejected_progress_classifies_stage_and_failure_count() {
        let cases = [
            (
                "registry unregistered wild file",
                &[][..],
                GateStage::ContractHygiene {},
                1,
            ),
            (
                "check-docs link broken",
                &["a::b".to_owned()],
                GateStage::StaticAudit {},
                1,
            ),
            ("clippy denied", &[][..], GateStage::Build {}, 1),
            (
                "regression: check-tests.sh fails",
                &[][..],
                GateStage::FullRegression {},
                1,
            ),
            (
                "012.sh scenario failed",
                &["t1".to_owned(), "t2".to_owned()],
                GateStage::TaskScenario {},
                2,
            ),
        ];
        for (reason, failing, stage, count) in cases {
            let p = rejected_stage_progress(reason, failing);
            assert_eq!((p.reached, p.failed_checks), (stage, count));
        }
    }

    #[test]
    fn decide_populates_accepted_or_rejected_stage_progress() {
        let verdict = r#"{"verdict":"accepted","reason":"ok"}"#;
        assert_eq!(
            decide(&run(verdict), Some(verdict)).unwrap().stage_progress,
            GateStageProgress::accepted()
        );
        let line = r#"{"verdict":"rejected","reason":"regression: check-tests.sh fails"}"#;
        let bad = decide(&run(&format!("test a::one ... FAILED\n{line}")), Some(line)).unwrap();
        assert!(!bad.accepted);
        assert_eq!(bad.stage_progress.reached, GateStage::FullRegression {});
        assert!(bad.stage_progress.failed_checks >= 1);
    }
}

#[cfg(test)]
mod cargo_registry_gap_tests {
    use super::*;

    // Exact shape captured on the gate node (cargo 1.95, CARGO_NET_OFFLINE=true):
    // the shell `bar` helper prefixes every metadata.log line with "| metadata: ".
    const GATE_LOG: &str = "| metadata: error: failed to download `anstream v1.0.0`\n\
                            | metadata: \n\
                            | metadata: Caused by:\n\
                            | metadata:   attempting to make an HTTP request, but --offline was specified\n";

    #[test]
    fn extracts_missing_crate_from_prefixed_offline_signature() {
        let gap = cargo_offline_registry_gap(GATE_LOG).expect("gap detected");
        assert_eq!(gap.name, "anstream");
        assert_eq!(gap.version, "1.0.0");
        let reason = cargo_registry_gap_reason(&gap);
        assert!(reason.contains("anstream v1.0.0"));
        assert!(reason.contains("cargo fetch --locked"));
        assert!(reason.contains("host toolchain registry drift"));
    }

    #[test]
    fn tolerates_control_plane_stderr_prefix_and_v_prefix() {
        let log = "! error: failed to download `clap_builder v4.5.0`\n\
                   ! Caused by: you are in the offline mode\n";
        let gap = cargo_offline_registry_gap(log).expect("gap detected");
        assert_eq!(gap.name, "clap_builder");
        assert_eq!(gap.version, "4.5.0");
    }

    #[test]
    fn ignores_download_failure_without_offline_marker() {
        // A network/registry outage without the offline marker is not the
        // stale-CARGO_HOME drift this classification targets.
        let log = "error: failed to download `anstream v1.0.0`\n\
                   Caused by: failed to connect to static.crates.io\n";
        assert!(cargo_offline_registry_gap(log).is_none());
    }

    #[test]
    fn ignores_offline_error_without_download_signature() {
        let log = "error: manifest path `/repo/Cargo.toml` does not exist\n\
                   note: run with `--offline` to disable network access\n";
        assert!(cargo_offline_registry_gap(log).is_none());
    }

    #[test]
    fn first_download_match_wins() {
        let log = "error: failed to download `aaa v0.1.0`\n\
                   error: failed to download `bbb v2.3.4`\n\
                   attempting to make an HTTP request, but --offline was specified\n";
        let gap = cargo_offline_registry_gap(log).expect("gap detected");
        assert_eq!((gap.name.as_str(), gap.version.as_str()), ("aaa", "0.1.0"));
    }
}
