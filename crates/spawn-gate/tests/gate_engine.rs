#![allow(missing_docs)]

use std::collections::{BTreeMap, VecDeque};

use spawn_gate::{
    BaseCacheKey, BaseCacheKeyInputs, BaseCacheResult, EXIT_BASE_DISAGREES, EXIT_HOST_FAULT,
    EXIT_NO_ROOM, EXIT_OK, GateFact, GateOutcome, GateRequest, ProtectedRules, RunOutcome, RunTree,
    ScenarioExecutor, ScenarioHeader, ScenarioKind, ScenarioSpec, VerdictKind,
    check_protected_and_build, extract_metric_line, run_gate,
};

/// Scripted executor: each `(tree, scenario)` key gets FIFO code/stdout
/// queues; every invocation is recorded in [`ScriptedExec::calls`] so tests
/// can prove cache reuse makes zero scenario calls. Error queues inject
/// executor infrastructure failures (e.g. `sandbox_never_started`).
struct ScriptedExec {
    replies: BTreeMap<(bool, String), VecDeque<i32>>,
    stdouts: BTreeMap<(bool, String), VecDeque<String>>,
    errors: BTreeMap<(bool, String), VecDeque<String>>,
    calls: Vec<(bool, String)>,
}

impl ScriptedExec {
    fn new() -> Self {
        Self {
            replies: BTreeMap::new(),
            stdouts: BTreeMap::new(),
            errors: BTreeMap::new(),
            calls: Vec::new(),
        }
    }

    fn push(&mut self, tree: RunTree, scenario: &str, code: i32, stdout: &str) {
        let key = (matches!(tree, RunTree::Candidate), scenario.to_string());
        self.replies.entry(key.clone()).or_default().push_back(code);
        self.stdouts
            .entry(key)
            .or_default()
            .push_back(stdout.to_string());
    }

    fn push_error(&mut self, tree: RunTree, scenario: &str, message: &str) {
        let key = (matches!(tree, RunTree::Candidate), scenario.to_string());
        self.errors
            .entry(key)
            .or_default()
            .push_back(message.to_string());
    }

    fn call_count(&self, tree: RunTree, scenario: &str) -> usize {
        let is_candidate = matches!(tree, RunTree::Candidate);
        self.calls
            .iter()
            .filter(|(candidate, name)| *candidate == is_candidate && name == scenario)
            .count()
    }
}

impl ScenarioExecutor for ScriptedExec {
    fn run(&mut self, tree: RunTree, scenario: &str) -> Result<RunOutcome, String> {
        let key = (matches!(tree, RunTree::Candidate), scenario.to_string());
        self.calls.push(key.clone());
        if let Some(queue) = self.errors.get_mut(&key)
            && let Some(message) = queue.pop_front()
        {
            return Err(message);
        }
        let code = self
            .replies
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or(0);
        let stdout = self
            .stdouts
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_default();
        Ok(RunOutcome {
            exit_code: code,
            stdout,
            stderr: String::new(),
            duration_ms: 12,
        })
    }
}

fn base_req() -> GateRequest {
    GateRequest {
        base_commit: "1111111111111111111111111111111111111111".into(),
        candidate_commit: "2222222222222222222222222222222222222222".into(),
        protected_rules_text: Some(
            "rsi/\nscripts/\nweb/\n!web/src/\n!web/test/\nrust-toolchain.toml\n".into(),
        ),
        changed_paths: vec![
            "crates/spawn-core/src/lib.rs".into(),
            "web/src/App.tsx".into(),
        ],
        cargo_manifests: Vec::new(),
        rust_sources: Vec::new(),
        task_scenario: Some(ScenarioSpec {
            name: "180.sh".into(),
            kind: ScenarioKind::Task,
            header: ScenarioHeader::default(),
            quarantined: false,
        }),
        regression_scenarios: vec![
            ScenarioSpec {
                name: "check-tests.sh".into(),
                kind: ScenarioKind::Check,
                header: ScenarioHeader::default(),
                quarantined: false,
            },
            ScenarioSpec {
                name: "001.sh".into(),
                kind: ScenarioKind::Objective,
                header: ScenarioHeader::default(),
                quarantined: false,
            },
            ScenarioSpec {
                name: "029.sh".into(),
                kind: ScenarioKind::Objective,
                header: ScenarioHeader {
                    ratchet: false,
                    task_only: true,
                },
                quarantined: false,
            },
        ],
        base_cached: BTreeMap::new(),
        base_cache_keys: BTreeMap::new(),
        base_check: None,
    }
}

/// Fixed full v2 cache key for the single `001.sh` scenario used by
/// [`single_scenario_req`]. Tests that need a stale/different key compute
/// their own [`BaseCacheKey`] with changed inputs.
fn fixed_test_cache_key() -> String {
    let deps: &[(&str, &[u8])] = &[];
    let inputs = BaseCacheKeyInputs {
        base_commit: "1111111111111111111111111111111111111111",
        scenario_name: "001.sh",
        scenario_bytes: b"#!/bin/sh\nexit 0\n",
        gate_key: "test-gate-key",
        toolchain_key: "test-toolchain",
        scenarios_key: "test-scenarios",
        binds_key: "test-binds",
        runs_alone: false,
        depends_on: deps,
    };
    BaseCacheKey::compute_v2(&inputs).as_str().to_string()
}

/// Request with only the task scenario (`180.sh`) and no regression suite.
fn task_only_req(base_check: Option<&str>) -> GateRequest {
    let mut req = base_req();
    req.regression_scenarios = Vec::new();
    req.base_check = base_check.map(str::to_string);
    req
}

/// Request with exactly one regression scenario of the given kind and an
/// optional cached base classification. A cached result is bound to the
/// scenario's full v2 key via `base_cache_keys` (Codex R2 finding 12).
fn single_scenario_req(
    kind: ScenarioKind,
    cached: Option<BaseCacheResult>,
    base_check: Option<&str>,
) -> GateRequest {
    let mut req = base_req();
    req.task_scenario = None;
    req.regression_scenarios = vec![ScenarioSpec {
        name: "001.sh".to_string(),
        kind,
        header: ScenarioHeader::default(),
        quarantined: false,
    }];
    if let Some(result) = cached {
        let key = fixed_test_cache_key();
        req.base_cache_keys
            .insert("001.sh".to_string(), key.clone());
        req.base_cached.insert(key, result);
    }
    req.base_check = base_check.map(str::to_string);
    req
}

fn verdict_of(out: GateOutcome) -> spawn_gate::GateVerdict {
    match out.fact {
        Some(GateFact::Verdict(v)) => v,
        other => panic!("expected Verdict fact, got {other:?}"),
    }
}

fn host_fault_of(out: GateOutcome) -> spawn_gate::HostFaultFact {
    match out.fact {
        Some(GateFact::HostFault(f)) => f,
        other => panic!("expected HostFault fact, got {other:?}"),
    }
}

fn cannot_judge_of(out: GateOutcome) -> spawn_gate::CannotJudgeFact {
    match out.fact {
        Some(GateFact::CannotJudge(f)) => f,
        other => panic!("expected CannotJudge fact, got {other:?}"),
    }
}

fn no_room_of(out: GateOutcome) -> spawn_gate::NoRoomFact {
    match out.fact {
        Some(GateFact::NoRoom(f)) => f,
        other => panic!("expected NoRoom fact, got {other:?}"),
    }
}

/// NoRoom facts mirror the shell disk/slot schema and carry no `runs`
/// field; the chronological run codes are pinned in the gate log line.
fn log_has(out: &GateOutcome, needle: &str) -> bool {
    out.log_lines.iter().any(|line| line.contains(needle))
}

#[test]
fn protected_rules_honor_negations_and_reject_build_rs() {
    let rules = ProtectedRules::parse("rsi/\nweb/\n!web/src/\n");
    assert!(
        check_protected_and_build(&rules, &["web/src/App.tsx"])
            .unwrap()
            .is_none()
    );
    let touched = check_protected_and_build(&rules, &["web/vite.config.ts"])
        .unwrap()
        .expect("vite.config.ts protected");
    assert!(touched.reason.contains("protected"));

    let build_rs = check_protected_and_build(&rules, &["crates/x/build.rs"])
        .unwrap()
        .expect("build.rs blocked");
    assert!(build_rs.reason.contains("build-time"));
}

#[test]
fn gate_rejects_assert_true_via_spawn_check() {
    let mut req = base_req();
    req.rust_sources.push((
        "crates/spawn-core/src/lib.rs".into(),
        "#![forbid(unsafe_code)]\n#[test]\nfn fake() { assert!(true); }\n".into(),
        true,
    ));
    let mut exec = ScriptedExec::new();
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let Some(GateFact::Verdict(v)) = out.fact else {
        panic!("expected verdict: {out:?}");
    };
    assert_eq!(v.verdict, VerdictKind::Rejected);
    assert!(v.reason.as_deref().unwrap_or("").contains("assert!(true)"));
}

#[test]
fn gate_accepts_red_before_green_3_of_3_with_metric_and_flake_retry() {
    let req = base_req();
    let mut exec = ScriptedExec::new();
    // Base fails task 2/2 times.
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 1, "");
    // Candidate passes 3/3 times; first run emits single METRIC.
    exec.push(
        RunTree::Candidate,
        "180.sh",
        0,
        "ok\nMETRIC gate_ms ms=42.5\n",
    );
    exec.push(RunTree::Candidate, "180.sh", 0, "ok\n");
    exec.push(RunTree::Candidate, "180.sh", 0, "ok\n");
    // check-tests flakes once, passes on retry.
    exec.push(RunTree::Candidate, "check-tests.sh", 1, "");
    exec.push(RunTree::Candidate, "check-tests.sh", 0, "");
    // 001 passes immediately (base-first default code 0 = solved).
    exec.push(RunTree::Candidate, "001.sh", 0, "");

    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let Some(GateFact::Verdict(ref v)) = out.fact else {
        panic!("expected verdict");
    };
    assert_eq!(v.verdict, VerdictKind::Accepted);
    assert_eq!(v.metric.as_deref(), Some("METRIC gate_ms ms=42.5"));
    assert_eq!(v.flakes, vec!["check-tests.sh"]);
    assert_eq!(v.passed, vec!["check-tests.sh", "001.sh"]);

    // Verify JSON starts with {"v":1 and validates clean single line.
    let line = out.fact.unwrap().to_json_line();
    assert!(line.starts_with("{\"v\":1,"), "{line}");
    assert!(!line.contains('\n'));
}

#[test]
fn gate_classifies_base_disagrees_regression_and_validator_defect() {
    // 1. Base disagrees (1 then 0 -> exit 4).
    let req = base_req();
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 0, "");
    let disagree = run_gate(&req, &mut exec);
    assert_eq!(disagree.exit_code, EXIT_BASE_DISAGREES);
    assert!(disagree.fact.is_none());
    assert!(
        disagree
            .log_lines
            .iter()
            .any(|l| l.contains("exited 1, then 0 on the base"))
    );

    // 2. Regression fails twice on candidate, passes on base -> Rejected.
    let mut exec2 = ScriptedExec::new();
    exec2.push(RunTree::Base, "180.sh", 1, "");
    exec2.push(RunTree::Base, "180.sh", 1, "");
    exec2.push(RunTree::Candidate, "180.sh", 0, "");
    exec2.push(RunTree::Candidate, "180.sh", 0, "");
    exec2.push(RunTree::Candidate, "180.sh", 0, "");
    exec2.push(RunTree::Candidate, "check-tests.sh", 1, "");
    exec2.push(RunTree::Candidate, "check-tests.sh", 1, "");
    exec2.push(RunTree::Base, "check-tests.sh", 0, "");
    let regr = run_gate(&req, &mut exec2);
    assert_eq!(regr.exit_code, EXIT_OK);
    let v = verdict_of(regr);
    assert_eq!(v.verdict, VerdictKind::Rejected);
    assert_eq!(
        v.reason.as_deref(),
        Some("regression: check-tests.sh fails on the candidate")
    );

    // 3. Fails twice on candidate AND fails on base -> HostFault (validator_defect, exit 6).
    let mut exec3 = ScriptedExec::new();
    exec3.push(RunTree::Base, "180.sh", 1, "");
    exec3.push(RunTree::Base, "180.sh", 1, "");
    exec3.push(RunTree::Candidate, "180.sh", 0, "");
    exec3.push(RunTree::Candidate, "180.sh", 0, "");
    exec3.push(RunTree::Candidate, "180.sh", 0, "");
    exec3.push(RunTree::Candidate, "check-tests.sh", 1, "");
    exec3.push(RunTree::Candidate, "check-tests.sh", 1, "");
    exec3.push(RunTree::Base, "check-tests.sh", 1, "");
    let fault = run_gate(&req, &mut exec3);
    assert_eq!(fault.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(fault);
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.validator_defects, vec!["check-tests.sh"]);
}

#[test]
fn cache_key_v2_and_metric_extraction_are_deterministic() {
    let inputs = BaseCacheKeyInputs {
        base_commit: "abc",
        scenario_name: "001.sh",
        scenario_bytes: b"echo ok",
        gate_key: "gate",
        toolchain_key: "tc",
        scenarios_key: "sc",
        binds_key: "binds",
        runs_alone: false,
        depends_on: &[],
    };
    let k1 = BaseCacheKey::compute_v2(&inputs);
    let k2 = BaseCacheKey::compute_v2(&inputs);
    assert_eq!(k1, k2);
    let mut changed = inputs.clone();
    changed.base_commit = "abd";
    let k3 = BaseCacheKey::compute_v2(&changed);
    assert_ne!(k1, k3);
    assert_eq!(k1.as_str().len(), 64);

    assert_eq!(
        extract_metric_line("hi\nMETRIC latency ms=12.5\n"),
        Some("METRIC latency ms=12.5".to_string())
    );
    assert_eq!(extract_metric_line("METRIC a x=1\nMETRIC b y=2\n"), None);
    let _ = BaseCacheResult::Solved;
}

// ---------------------------------------------------------------------------
// Task scenario base matrix (item 7)
// ---------------------------------------------------------------------------

#[test]
fn task_base_exit0_is_exact_solved_on_base_rejection() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.verdict, VerdictKind::Rejected);
    assert_eq!(
        v.reason.as_deref(),
        Some("scenario already passes on the base")
    );
    assert_eq!(exec.call_count(RunTree::Base, "180.sh"), 1);
    assert_eq!(exec.call_count(RunTree::Candidate, "180.sh"), 0);
}

#[test]
fn task_base_exit6_is_cannot_judge_and_carries_base_check() {
    let req = task_only_req(Some("check-tests.sh"));
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 6, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let cj = cannot_judge_of(out);
    assert_eq!(cj.scenario, "180.sh");
    assert_eq!(cj.runs, "6");
    assert_eq!(cj.base_check.as_deref(), Some("check-tests.sh"));
}

#[test]
fn task_base_exit5_is_no_room() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 5, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_NO_ROOM);
    assert!(log_has(&out, "(runs 5)"));
    let nr = no_room_of(out);
    assert_eq!(nr.base_check, None);
}

#[test]
fn task_base_exit2_is_host_fault_with_code() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 2, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert_eq!(hf.runs, "2");
    assert!(hf.reason.contains("exited 2"));
}

#[test]
fn task_base_one_then_five_routes_no_room() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 5, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_NO_ROOM);
    assert!(log_has(&out, "(runs 1,5)"));
    no_room_of(out);
}

#[test]
fn task_base_one_then_six_routes_cannot_judge() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 6, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    assert_eq!(cannot_judge_of(out).runs, "1,6");
}

#[test]
fn task_base_one_then_two_routes_host_fault() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 2, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    assert_eq!(host_fault_of(out).runs, "1,2");
}

#[test]
fn task_candidate_later_nonzero_is_immediate_unstable_rejection() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Candidate, "180.sh", 0, "METRIC task ms=1\n");
    exec.push(RunTree::Candidate, "180.sh", 1, "");
    // The third attempt must never run after the second fails.
    exec.push(RunTree::Candidate, "180.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.verdict, VerdictKind::Rejected);
    let reason = v.reason.unwrap_or_default();
    assert!(reason.contains("unstable"), "{reason}");
    assert!(reason.contains("(0,1)"), "{reason}");
    assert!(reason.contains("3 of 3"), "{reason}");
    assert_eq!(exec.call_count(RunTree::Candidate, "180.sh"), 2);
}

// ---------------------------------------------------------------------------
// Objective base-first classification (uncached) and cache short-circuits
// ---------------------------------------------------------------------------

#[test]
fn objective_uncached_base_1_1_reuses_with_zero_candidate_calls() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 1, "");
    exec.push(RunTree::Base, "001.sh", 1, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.verdict, VerdictKind::Accepted);
    assert_eq!(v.reused, vec!["001.sh"]);
    assert!(v.passed.is_empty());
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 2);
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 0);
}

#[test]
fn objective_uncached_base_1_0_is_exit4_without_fact() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 1, "");
    exec.push(RunTree::Base, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_BASE_DISAGREES);
    assert!(out.fact.is_none());
    assert!(
        out.log_lines
            .iter()
            .any(|l| l.contains("exited 1, then 0 on the base"))
    );
}

#[test]
fn objective_uncached_base_0_then_candidate_default_0_passes() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, "");
    // Candidate queue empty -> scripted default code 0.
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.passed, vec!["001.sh"]);
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 1);
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 1);
}

#[test]
fn objective_base_first_code_6_5_2_route_to_facts() {
    for (code, expected_exit, kind) in [
        (6, EXIT_HOST_FAULT, "cannot"),
        (5, EXIT_NO_ROOM, "room"),
        (2, EXIT_HOST_FAULT, "fault"),
    ] {
        let req = single_scenario_req(ScenarioKind::Objective, None, None);
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Base, "001.sh", code, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(out.exit_code, expected_exit, "code {code}");
        match kind {
            "cannot" => assert_eq!(cannot_judge_of(out).runs, code.to_string()),
            "room" => {
                assert!(log_has(&out, &format!("(runs {code})")));
                no_room_of(out);
            }
            _ => assert_eq!(host_fault_of(out).runs, code.to_string()),
        }
    }
}

#[test]
fn objective_base_1_then_5_6_2_route_with_full_runs() {
    for (second, expected_exit, kind) in [
        (5, EXIT_NO_ROOM, "room"),
        (6, EXIT_HOST_FAULT, "cannot"),
        (2, EXIT_HOST_FAULT, "fault"),
    ] {
        let req = single_scenario_req(ScenarioKind::Objective, None, None);
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Base, "001.sh", 1, "");
        exec.push(RunTree::Base, "001.sh", second, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(out.exit_code, expected_exit, "second code {second}");
        let runs = format!("1,{second}");
        match kind {
            "room" => {
                assert!(log_has(&out, &format!("(runs {runs})")));
                no_room_of(out);
            }
            "cannot" => assert_eq!(cannot_judge_of(out).runs, runs),
            _ => assert_eq!(host_fault_of(out).runs, runs),
        }
    }
}

#[test]
fn cached_unsolved_short_circuits_without_any_call() {
    let req = single_scenario_req(
        ScenarioKind::Objective,
        Some(BaseCacheResult::Unsolved),
        None,
    );
    let mut exec = ScriptedExec::new();
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.reused, vec!["001.sh"]);
    assert!(
        exec.calls.is_empty(),
        "cached unsolved must make zero calls"
    );
}

#[test]
fn cached_solved_skips_base_first_and_runs_candidate() {
    let req = single_scenario_req(ScenarioKind::Objective, Some(BaseCacheResult::Solved), None);
    let mut exec = ScriptedExec::new();
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.passed, vec!["001.sh"]);
    assert_eq!(exec.calls, vec![(true, "001.sh".to_string())]);
}

// ---------------------------------------------------------------------------
// Check scenario candidate-first matrix
// ---------------------------------------------------------------------------

#[test]
fn check_candidate_1_0_is_flake_passed_without_base_confirm() {
    let req = single_scenario_req(ScenarioKind::Check, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.flakes, vec!["001.sh"]);
    assert_eq!(v.passed, vec!["001.sh"]);
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 0);
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 2);
}

#[test]
fn check_pair_1_1_base_0_rejects_exact_sentinel() {
    let req = single_scenario_req(ScenarioKind::Check, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Base, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.verdict, VerdictKind::Rejected);
    assert_eq!(
        v.reason.as_deref(),
        Some("regression: 001.sh fails on the candidate")
    );
}

#[test]
fn check_pair_1_1_base_1_is_validator_defect() {
    let req = single_scenario_req(ScenarioKind::Check, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Base, "001.sh", 1, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.validator_defects, vec!["001.sh"]);
    assert_eq!(hf.runs, "1,1,1");
}

#[test]
fn check_pair_1_1_base_5_6_2_route_to_facts() {
    for (base_code, expected_exit, kind, runs) in [
        (5, EXIT_NO_ROOM, "room", "1,1,5"),
        (6, EXIT_HOST_FAULT, "cannot", "1,1,6"),
        (2, EXIT_HOST_FAULT, "fault", "1,1,2"),
    ] {
        let req = single_scenario_req(ScenarioKind::Check, None, Some("check-tests.sh"));
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Candidate, "001.sh", 1, "");
        exec.push(RunTree::Candidate, "001.sh", 1, "");
        exec.push(RunTree::Base, "001.sh", base_code, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(out.exit_code, expected_exit, "base code {base_code}");
        match kind {
            "room" => {
                assert!(log_has(&out, &format!("(runs {runs})")));
                let nr = no_room_of(out);
                assert_eq!(nr.base_check.as_deref(), Some("check-tests.sh"));
            }
            "cannot" => assert_eq!(cannot_judge_of(out).runs, runs),
            _ => assert_eq!(host_fault_of(out).runs, runs),
        }
    }
}

#[test]
fn check_first_or_second_non_vote_codes_route_through_router() {
    // First candidate code 5/6/127.
    for (code, expected_exit, kind) in [
        (5, EXIT_NO_ROOM, "room"),
        (6, EXIT_HOST_FAULT, "cannot"),
        (127, EXIT_HOST_FAULT, "fault"),
    ] {
        let req = single_scenario_req(ScenarioKind::Check, None, None);
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Candidate, "001.sh", code, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(out.exit_code, expected_exit, "first code {code}");
        match kind {
            "room" => {
                assert!(log_has(&out, &format!("(runs {code})")));
                no_room_of(out);
            }
            "cannot" => assert_eq!(cannot_judge_of(out).runs, code.to_string()),
            _ => assert_eq!(host_fault_of(out).runs, code.to_string()),
        }
        assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 0);
    }

    // Pair 1,5 on the candidate routes to NoRoom without a base call.
    let req = single_scenario_req(ScenarioKind::Check, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 5, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_NO_ROOM);
    assert!(log_has(&out, "(runs 1,5)"));
    no_room_of(out);
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 0);
}

// ---------------------------------------------------------------------------
// Numbered Objective candidate flow: 1,0 -> base confirm -> third run
// ---------------------------------------------------------------------------

#[test]
fn objective_1_0_base0_third0_is_unstable_cannot_judge() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    // Base classification first run = 0 (solved). The late matrix runs b3=0
    // and the confirming b4=0 before the decisive third candidate run.
    exec.push(RunTree::Base, "001.sh", 0, "");
    exec.push(RunTree::Base, "001.sh", 0, "");
    exec.push(RunTree::Base, "001.sh", 0, "");
    // Candidate: 1, 0, then decisive third run 0.
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let cj = cannot_judge_of(out);
    assert_eq!(cj.runs, "1,0,0");
    assert!(cj.scenario == "001.sh");
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 3);
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 3);
}

#[test]
fn objective_1_0_base0_third1_rejects_two_of_three() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, ""); // classification solved
    exec.push(RunTree::Base, "001.sh", 0, ""); // late b3 pass
    exec.push(RunTree::Base, "001.sh", 0, ""); // late b4 confirm pass
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.verdict, VerdictKind::Rejected);
    let reason = v.reason.unwrap_or_default();
    assert!(
        reason.starts_with("regression: 001.sh fails on the candidate:"),
        "{reason}"
    );
    assert!(
        reason.contains("two of three candidate runs failed (1,0,1)"),
        "{reason}"
    );
}

#[test]
fn objective_1_0_base0_third_5_6_2_route() {
    for (third, expected_exit, kind, runs) in [
        (5, EXIT_NO_ROOM, "room", "1,0,5"),
        (6, EXIT_HOST_FAULT, "cannot", "1,0,6"),
        (2, EXIT_HOST_FAULT, "fault", "1,0,2"),
    ] {
        let req = single_scenario_req(ScenarioKind::Objective, None, None);
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Base, "001.sh", 0, ""); // classification solved
        exec.push(RunTree::Base, "001.sh", 0, ""); // late b3 pass
        exec.push(RunTree::Base, "001.sh", 0, ""); // late b4 confirm pass
        exec.push(RunTree::Candidate, "001.sh", 1, "");
        exec.push(RunTree::Candidate, "001.sh", 0, "");
        exec.push(RunTree::Candidate, "001.sh", third, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(out.exit_code, expected_exit, "third code {third}");
        match kind {
            "room" => {
                assert!(log_has(&out, &format!("(runs {runs})")));
                no_room_of(out);
            }
            "cannot" => assert_eq!(cannot_judge_of(out).runs, runs),
            _ => assert_eq!(host_fault_of(out).runs, runs),
        }
    }
}

#[test]
fn objective_1_0_base_1_is_validator_defect() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, ""); // classification: solved
    exec.push(RunTree::Base, "001.sh", 1, ""); // confirmation: defect
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.validator_defects, vec!["001.sh"]);
    assert_eq!(hf.runs, "1,0,1");
}

#[test]
fn objective_1_0_base_5_6_2_route_with_combined_runs() {
    for (base_code, expected_exit, kind, runs) in [
        (5, EXIT_NO_ROOM, "room", "1,0,5"),
        (6, EXIT_HOST_FAULT, "cannot", "1,0,6"),
        (2, EXIT_HOST_FAULT, "fault", "1,0,2"),
    ] {
        let req = single_scenario_req(ScenarioKind::Objective, None, None);
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Base, "001.sh", 0, "");
        exec.push(RunTree::Base, "001.sh", base_code, "");
        exec.push(RunTree::Candidate, "001.sh", 1, "");
        exec.push(RunTree::Candidate, "001.sh", 0, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(
            out.exit_code, expected_exit,
            "base confirm code {base_code}"
        );
        match kind {
            "room" => {
                assert!(log_has(&out, &format!("(runs {runs})")));
                no_room_of(out);
            }
            "cannot" => assert_eq!(cannot_judge_of(out).runs, runs),
            _ => assert_eq!(host_fault_of(out).runs, runs),
        }
    }
}

#[test]
fn objective_pair_1_1_uses_shared_base_confirm_matrix() {
    // Late double base 0,0 -> exact regression rejection (two candidate votes).
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, ""); // classification solved
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Base, "001.sh", 0, ""); // late b3 passes
    exec.push(RunTree::Base, "001.sh", 0, ""); // late b4 confirms
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    assert_eq!(
        verdict_of(out).reason.as_deref(),
        Some("regression: 001.sh fails on the candidate")
    );
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 3);
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 2);

    // Late b3=1 -> validator defect with combined runs `1,1,1` (b4 not run).
    let req2 = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec2 = ScriptedExec::new();
    exec2.push(RunTree::Base, "001.sh", 0, "");
    exec2.push(RunTree::Candidate, "001.sh", 1, "");
    exec2.push(RunTree::Candidate, "001.sh", 1, "");
    exec2.push(RunTree::Base, "001.sh", 1, "");
    let out2 = run_gate(&req2, &mut exec2);
    assert_eq!(out2.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out2);
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.runs, "1,1,1");
    assert_eq!(exec2.call_count(RunTree::Base, "001.sh"), 2);
}

#[test]
fn objective_candidate_non_vote_codes_never_quietly_reject() {
    // First candidate code 127 -> HostFault with the raw code.
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, "");
    exec.push(RunTree::Candidate, "001.sh", 127, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    assert_eq!(host_fault_of(out).runs, "127");

    // First code 5 -> NoRoom.
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, "");
    exec.push(RunTree::Candidate, "001.sh", 5, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_NO_ROOM);
    assert!(log_has(&out, "(runs 5)"));
    no_room_of(out);

    // Pair 1,6 -> CannotJudge.
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, "");
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 6, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    assert_eq!(cannot_judge_of(out).runs, "1,6");
}

// ---------------------------------------------------------------------------
// Executor launch faults
// ---------------------------------------------------------------------------

#[test]
fn launch_error_with_marker_sentinel_becomes_sandbox_never_started_fault() {
    let req = single_scenario_req(ScenarioKind::Check, None, None);
    let mut exec = ScriptedExec::new();
    exec.push_error(
        RunTree::Candidate,
        "001.sh",
        "sandbox_never_started: launcher marker absent; stderr tail: bwrap: error",
    );
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert_eq!(hf.evidence.as_deref(), Some("sandbox_never_started"));
    assert_eq!(hf.scenario, "001.sh");
}

#[test]
fn generic_executor_error_is_host_fault_without_evidence_sentinel() {
    let req = single_scenario_req(ScenarioKind::Check, None, None);
    let mut exec = ScriptedExec::new();
    exec.push_error(
        RunTree::Candidate,
        "001.sh",
        "sandbox plan failed: bad profile",
    );
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert!(hf.evidence.is_none());
    assert!(hf.reason.contains("bad profile"));
}

// ---------------------------------------------------------------------------
// Codex R2 finding 11: global Base-before-Candidate phase ordering and the
// full objective late-base matrix parity with scripts/rsi/gate.sh
// ---------------------------------------------------------------------------

#[test]
fn baseline_phase_runs_every_base_before_any_candidate() {
    let mut req = base_req();
    req.regression_scenarios = vec![
        ScenarioSpec {
            name: "001.sh".into(),
            kind: ScenarioKind::Objective,
            header: ScenarioHeader::default(),
            quarantined: false,
        },
        ScenarioSpec {
            name: "002.sh".into(),
            kind: ScenarioKind::Objective,
            header: ScenarioHeader::default(),
            quarantined: false,
        },
        ScenarioSpec {
            name: "check-x.sh".into(),
            kind: ScenarioKind::Check,
            header: ScenarioHeader::default(),
            quarantined: false,
        },
    ];
    let mut exec = ScriptedExec::new();
    // Task base matrix: exit 1 twice agrees.
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 1, "");
    // 001 base passes once -> solved.
    exec.push(RunTree::Base, "001.sh", 0, "");
    // 002 base fails twice -> unsolved -> reused with no candidate run.
    exec.push(RunTree::Base, "002.sh", 1, "");
    exec.push(RunTree::Base, "002.sh", 1, "");
    // Task candidate 3/3 pass.
    exec.push(RunTree::Candidate, "180.sh", 0, "");
    exec.push(RunTree::Candidate, "180.sh", 0, "");
    exec.push(RunTree::Candidate, "180.sh", 0, "");
    // 001 candidate passes on its first run.
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    // Check-x candidate passes on its first run (Check has no base phase).
    exec.push(RunTree::Candidate, "check-x.sh", 0, "");

    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.verdict, VerdictKind::Accepted);
    // The exact chronological trace proves ALL base executions precede ANY
    // candidate execution, in shell job order (task first, then regressions).
    assert_eq!(
        exec.calls,
        vec![
            (false, "180.sh".to_string()),
            (false, "180.sh".to_string()),
            (false, "001.sh".to_string()),
            (false, "002.sh".to_string()),
            (false, "002.sh".to_string()),
            (true, "180.sh".to_string()),
            (true, "180.sh".to_string()),
            (true, "180.sh".to_string()),
            (true, "001.sh".to_string()),
            (true, "check-x.sh".to_string()),
        ]
    );
    assert_eq!(v.passed, vec!["001.sh", "check-x.sh"]);
    assert_eq!(v.reused, vec!["002.sh"]);
}

#[test]
fn task_candidate_exit6_is_cannot_judge_runs_6() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Candidate, "180.sh", 6, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    assert_eq!(cannot_judge_of(out).runs, "6");
    assert_eq!(exec.call_count(RunTree::Candidate, "180.sh"), 1);
}

#[test]
fn task_candidate_second_run_exit6_is_cannot_judge_runs_6() {
    let req = task_only_req(None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Base, "180.sh", 1, "");
    exec.push(RunTree::Candidate, "180.sh", 0, "METRIC task ms=1\n");
    exec.push(RunTree::Candidate, "180.sh", 6, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    // The printer reports the literal result status "6", not the code list.
    assert_eq!(cannot_judge_of(out).runs, "6");
    assert_eq!(exec.call_count(RunTree::Candidate, "180.sh"), 2);
}

#[test]
fn objective_1_0_late_base_0_1_is_validator_defect_without_third_candidate() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, ""); // baseline classification: solved
    exec.push(RunTree::Base, "001.sh", 0, ""); // late b3 pass
    exec.push(RunTree::Base, "001.sh", 1, ""); // late b4 -> defect
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.validator_defects, vec!["001.sh"]);
    assert_eq!(hf.runs, "1,0,0,1");
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 2);
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 3);
    assert_eq!(
        exec.calls,
        vec![
            (false, "001.sh".to_string()),
            (true, "001.sh".to_string()),
            (true, "001.sh".to_string()),
            (false, "001.sh".to_string()),
            (false, "001.sh".to_string()),
        ]
    );
}

#[test]
fn objective_1_0_late_base_0_x_routes_with_full_label() {
    for (late_code, expected_exit, kind, runs) in [
        (5, EXIT_NO_ROOM, "room", "1,0,0,5"),
        (6, EXIT_HOST_FAULT, "cannot", "1,0,0,6"),
        (2, EXIT_HOST_FAULT, "fault", "1,0,0,2"),
    ] {
        let req = single_scenario_req(ScenarioKind::Objective, None, None);
        let mut exec = ScriptedExec::new();
        exec.push(RunTree::Base, "001.sh", 0, ""); // classification
        exec.push(RunTree::Base, "001.sh", 0, ""); // b3 pass
        exec.push(RunTree::Base, "001.sh", late_code, ""); // b4 routes
        exec.push(RunTree::Candidate, "001.sh", 1, "");
        exec.push(RunTree::Candidate, "001.sh", 0, "");
        let out = run_gate(&req, &mut exec);
        assert_eq!(out.exit_code, expected_exit, "late b4 code {late_code}");
        match kind {
            "room" => {
                assert!(log_has(&out, &format!("(runs {runs})")));
                no_room_of(out);
            }
            "cannot" => assert_eq!(cannot_judge_of(out).runs, runs),
            _ => assert_eq!(host_fault_of(out).runs, runs),
        }
        assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 2);
        assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 3);
    }
}

#[test]
fn objective_pair_1_1_late_base_0_1_is_validator_defect() {
    let req = single_scenario_req(ScenarioKind::Objective, None, None);
    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, ""); // classification
    exec.push(RunTree::Base, "001.sh", 0, ""); // b3 pass
    exec.push(RunTree::Base, "001.sh", 1, ""); // b4 -> defect
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    exec.push(RunTree::Candidate, "001.sh", 1, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_HOST_FAULT);
    let hf = host_fault_of(out);
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.validator_defects, vec!["001.sh"]);
    assert_eq!(hf.runs, "1,1,0,1");
    assert_eq!(exec.call_count(RunTree::Candidate, "001.sh"), 2);
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 3);
}

// ---------------------------------------------------------------------------
// Codex R2 finding 12: cache identity is the full v2 key, never the name
// ---------------------------------------------------------------------------

#[test]
fn base_cache_full_key_hit_skips_base_phase() {
    let req = single_scenario_req(ScenarioKind::Objective, Some(BaseCacheResult::Solved), None);
    let mut exec = ScriptedExec::new();
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.passed, vec!["001.sh"]);
    assert_eq!(exec.calls, vec![(true, "001.sh".to_string())]);
}

#[test]
fn base_cache_changed_fingerprint_misses_stale_key() {
    let old_inputs = BaseCacheKeyInputs {
        base_commit: "1111111111111111111111111111111111111111",
        scenario_name: "001.sh",
        scenario_bytes: b"old-content",
        gate_key: "test-gate-key",
        toolchain_key: "test-toolchain",
        scenarios_key: "test-scenarios",
        binds_key: "test-binds",
        runs_alone: false,
        depends_on: &[],
    };
    let old_key = BaseCacheKey::compute_v2(&old_inputs).as_str().to_string();
    let new_key = fixed_test_cache_key();
    assert_ne!(old_key, new_key);

    let mut req = base_req();
    req.task_scenario = None;
    req.regression_scenarios = vec![ScenarioSpec {
        name: "001.sh".into(),
        kind: ScenarioKind::Objective,
        header: ScenarioHeader::default(),
        quarantined: false,
    }];
    // The request's current identity is the NEW key; the cached disposition
    // sits under the OLD key and must not be found.
    req.base_cache_keys.insert("001.sh".into(), new_key);
    req.base_cached.insert(old_key, BaseCacheResult::Solved);

    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 0, ""); // uncached classification
    exec.push(RunTree::Candidate, "001.sh", 0, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.passed, vec!["001.sh"]);
    assert_eq!(exec.call_count(RunTree::Base, "001.sh"), 1);
}

#[test]
fn base_cache_legacy_name_keyed_entry_is_ignored() {
    let mut req = base_req();
    req.task_scenario = None;
    req.regression_scenarios = vec![ScenarioSpec {
        name: "001.sh".into(),
        kind: ScenarioKind::Objective,
        header: ScenarioHeader::default(),
        quarantined: false,
    }];
    // Legacy name-keyed entry with no base_cache_keys binding: must be ignored.
    req.base_cached
        .insert("001.sh".into(), BaseCacheResult::Unsolved);

    let mut exec = ScriptedExec::new();
    exec.push(RunTree::Base, "001.sh", 1, "");
    exec.push(RunTree::Base, "001.sh", 1, "");
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.reused, vec!["001.sh"]);
    assert_eq!(
        exec.calls,
        vec![(false, "001.sh".to_string()), (false, "001.sh".to_string()),]
    );
}

#[test]
fn base_cache_zero_hex_key_is_honored_as_full_key() {
    let zero_key = "0".repeat(64);
    let mut req = base_req();
    req.task_scenario = None;
    req.regression_scenarios = vec![ScenarioSpec {
        name: "001.sh".into(),
        kind: ScenarioKind::Objective,
        header: ScenarioHeader::default(),
        quarantined: false,
    }];
    req.base_cache_keys
        .insert("001.sh".into(), zero_key.clone());
    req.base_cached.insert(zero_key, BaseCacheResult::Unsolved);

    let mut exec = ScriptedExec::new();
    let out = run_gate(&req, &mut exec);
    assert_eq!(out.exit_code, EXIT_OK);
    let v = verdict_of(out);
    assert_eq!(v.reused, vec!["001.sh"]);
    assert!(exec.calls.is_empty(), "a full-key hit must make zero calls");
}
