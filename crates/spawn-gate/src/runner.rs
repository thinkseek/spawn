//! Gate evaluation state machine: static checks, red-before-green, 3-of-3
//! candidate stability, and regression vs flake vs validator-defect classification.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use spawn_check::{Severity, audit_cargo_manifest, audit_crate_lint_attrs, audit_rust_tests};
use spawn_sandbox::{BwrapBackend, SandboxBackend, SandboxProfile};

use crate::protected::{ProtectedRules, check_protected_and_build};
use crate::verdict::{
    EXIT_BASE_DISAGREES, EXIT_HOST_FAULT, GateFact, GateVerdict, HostFaultFact, VerdictKind,
    extract_metric_line,
};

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
    /// Invariant `check-*.sh` scenario.
    Check,
    /// Previously landed objective regression scenario.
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
    /// Baseline failed with exit 1 (unsolved objective — skipped during regression).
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

/// Host process executor using `spawn-sandbox` [`BwrapBackend`] plans.
#[derive(Debug, Clone)]
pub struct ProcessExecutor {
    /// Baseline tree directory (the sandbox read-write bind root).
    pub base_dir: PathBuf,
    /// Candidate tree directory (the sandbox read-write bind root).
    pub candidate_dir: PathBuf,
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
        let root = match tree {
            RunTree::Base => &self.base_dir,
            RunTree::Candidate => &self.candidate_dir,
        };
        // The profile carries the workdir as the bwrap `--chdir` target and
        // the tree as the read-write bind; the launcher never calls
        // `Command::current_dir`, so the sandbox and the parent cannot drift.
        let profile = SandboxProfile::gate_scenario(
            root,
            &self.host_home,
            &self.approved_toolchain_paths,
            self.pg_socket.as_deref(),
            None,
            vec!["sh".to_string(), scenario.to_string()],
        )
        .map_err(|err| format!("sandbox profile for scenario `{scenario}`: {err}"))?;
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
        Ok(RunOutcome {
            exit_code: output.status.code().unwrap_or(128),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            duration_ms,
        })
    }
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
    /// Cached baseline outcomes per regression scenario name.
    pub base_cached: BTreeMap<String, BaseCacheResult>,
    /// Optional recovered `SPAWN_GATE_BASE_CHECK` name.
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
pub fn run_gate(req: &GateRequest, exec: &mut dyn ScenarioExecutor) -> GateOutcome {
    let mut log_lines = Vec::new();
    if let Err(outcome) = run_static_checks(req, &mut log_lines) {
        return *outcome;
    }

    let metric = if let Some(task) = &req.task_scenario {
        match run_task_scenario(req, task, exec, &mut log_lines) {
            Ok(metric) => metric,
            Err(outcome) => return *outcome,
        }
    } else {
        None
    };

    let summary = match run_regression_suite(req, exec, &mut log_lines) {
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
        quarantined: summary.quarantined,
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

fn run_task_scenario(
    req: &GateRequest,
    task: &ScenarioSpec,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<Option<String>, Box<GateOutcome>> {
    verify_task_base(req, &task.name, exec, log_lines)?;
    verify_task_candidate_3_of_3(req, &task.name, exec, log_lines)
}

fn verify_task_base(
    req: &GateRequest,
    name: &str,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<(), Box<GateOutcome>> {
    let base_1 = exec.run(RunTree::Base, name).map_err(|err| {
        host_fault_outcome(
            req,
            name,
            "base",
            "err",
            err,
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )
    })?;
    if base_1.exit_code != 1 {
        return Err(host_fault_outcome(
            req,
            name,
            "base",
            &base_1.exit_code.to_string(),
            format!(
                "{name} exited {} on the base (expected 1)",
                base_1.exit_code
            ),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        ));
    }
    let base_2 = exec.run(RunTree::Base, name).map_err(|err| {
        host_fault_outcome(
            req,
            name,
            "base",
            "1,err",
            err,
            None,
            Vec::new(),
            std::mem::take(log_lines),
        )
    })?;
    if base_2.exit_code == 0 {
        log_lines.push(format!(
            "| {name} exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts"
        ));
        log_lines.push(format!(
            "| stage gate aborted {}ms base: {name} again (unsolved needs two runs that agree)",
            base_2.duration_ms
        ));
        return Err(Box::new(GateOutcome {
            fact: None,
            exit_code: EXIT_BASE_DISAGREES,
            log_lines: std::mem::take(log_lines),
        }));
    }
    if base_2.exit_code != 1 {
        return Err(host_fault_outcome(
            req,
            name,
            "base",
            &format!("1,{}", base_2.exit_code),
            format!(
                "{name} exited 1, then {} on the base: a host or harness fault",
                base_2.exit_code
            ),
            None,
            Vec::new(),
            std::mem::take(log_lines),
        ));
    }
    Ok(())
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
        let cand = exec.run(RunTree::Candidate, name).map_err(|err| {
            host_fault_outcome(
                req,
                name,
                "sandbox",
                "err",
                err,
                Some("sandbox_never_started"),
                Vec::new(),
                std::mem::take(log_lines),
            )
        })?;
        codes.push(cand.exit_code);
        if attempt == 1 {
            metric = extract_metric_line(&cand.stdout);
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
    quarantined: Vec<String>,
}

fn run_regression_suite(
    req: &GateRequest,
    exec: &mut dyn ScenarioExecutor,
    log_lines: &mut Vec<String>,
) -> Result<RegressionSummary, Box<GateOutcome>> {
    let mut passed = Vec::new();
    let mut reused = Vec::new();
    let mut flakes = Vec::new();
    let mut quarantined = Vec::new();

    for spec in &req.regression_scenarios {
        if spec.header.ratchet || spec.header.task_only {
            continue;
        }
        if spec.quarantined {
            quarantined.push(spec.name.clone());
            continue;
        }
        if spec.kind == ScenarioKind::Objective
            && req.base_cached.get(&spec.name) == Some(&BaseCacheResult::Unsolved)
        {
            reused.push(spec.name.clone());
            continue;
        }

        let run_1 = exec.run(RunTree::Candidate, &spec.name).map_err(|err| {
            host_fault_outcome(
                req,
                &spec.name,
                "sandbox",
                "err",
                err,
                Some("sandbox_never_started"),
                Vec::new(),
                std::mem::take(log_lines),
            )
        })?;
        if run_1.exit_code == 0 {
            passed.push(spec.name.clone());
            continue;
        }

        let run_2 = exec.run(RunTree::Candidate, &spec.name).map_err(|err| {
            host_fault_outcome(
                req,
                &spec.name,
                "sandbox",
                &format!("{},err", run_1.exit_code),
                err,
                Some("sandbox_never_started"),
                Vec::new(),
                std::mem::take(log_lines),
            )
        })?;
        if run_2.exit_code == 0 {
            log_lines.push(format!(
                "| {} flaked once on candidate then passed",
                spec.name
            ));
            flakes.push(spec.name.clone());
            passed.push(spec.name.clone());
            continue;
        }

        let base_check_run = exec.run(RunTree::Base, &spec.name).map_err(|err| {
            host_fault_outcome(
                req,
                &spec.name,
                "candidate and base",
                &format!("{},{},err", run_1.exit_code, run_2.exit_code),
                err,
                None,
                Vec::new(),
                std::mem::take(log_lines),
            )
        })?;
        if base_check_run.exit_code != 0 {
            return Err(host_fault_outcome(
                req,
                &spec.name,
                "candidate and base",
                &format!("{},{}", run_1.exit_code, run_2.exit_code),
                format!(
                    "{} failed twice on the candidate and on the base: a validator defect, not a verdict on the candidate",
                    spec.name
                ),
                Some("validator_defect"),
                vec![spec.name.clone()],
                std::mem::take(log_lines),
            ));
        }

        return Err(reject_outcome(
            req,
            format!("regression: {} fails on the candidate", spec.name),
            std::mem::take(log_lines),
        ));
    }

    Ok(RegressionSummary {
        passed,
        reused,
        flakes,
        quarantined,
    })
}

#[allow(clippy::too_many_arguments)]
fn host_fault_outcome(
    req: &GateRequest,
    scenario: &str,
    on: &str,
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
        tree: (on == "sandbox").then(|| "candidate".to_string()),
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
