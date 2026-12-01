#![allow(missing_docs)]

use std::collections::{BTreeMap, VecDeque};

use spawn_gate::{
    BaseCacheKey, BaseCacheResult, EXIT_BASE_DISAGREES, EXIT_HOST_FAULT, EXIT_OK, GateFact,
    GateRequest, ProtectedRules, RunOutcome, RunTree, ScenarioExecutor, ScenarioHeader,
    ScenarioKind, ScenarioSpec, VerdictKind, check_protected_and_build, extract_metric_line,
    run_gate,
};

struct ScriptedExec {
    replies: BTreeMap<(bool, String), VecDeque<i32>>,
    stdouts: BTreeMap<(bool, String), VecDeque<String>>,
}

impl ScriptedExec {
    fn new() -> Self {
        Self {
            replies: BTreeMap::new(),
            stdouts: BTreeMap::new(),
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
}

impl ScenarioExecutor for ScriptedExec {
    fn run(&mut self, tree: RunTree, scenario: &str) -> Result<RunOutcome, String> {
        let key = (matches!(tree, RunTree::Candidate), scenario.to_string());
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
        base_check: None,
    }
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
    // 001 passes immediately.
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
    let Some(GateFact::Verdict(v)) = regr.fact else {
        panic!("expected verdict");
    };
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
    let Some(GateFact::HostFault(hf)) = fault.fact else {
        panic!("expected host fault");
    };
    assert_eq!(hf.evidence.as_deref(), Some("validator_defect"));
    assert_eq!(hf.validator_defects, vec!["check-tests.sh"]);
}

#[test]
fn cache_key_and_metric_extraction_are_deterministic() {
    let k1 = BaseCacheKey::compute("abc", "001.sh", b"echo ok", b"cargo build", "0.1.0");
    let k2 = BaseCacheKey::compute("abc", "001.sh", b"echo ok", b"cargo build", "0.1.0");
    let k3 = BaseCacheKey::compute("abd", "001.sh", b"echo ok", b"cargo build", "0.1.0");
    assert_eq!(k1, k2);
    assert_ne!(k1, k3);
    assert_eq!(k1.as_str().len(), 64);

    assert_eq!(
        extract_metric_line("hi\nMETRIC latency ms=12.5\n"),
        Some("METRIC latency ms=12.5".to_string())
    );
    assert_eq!(extract_metric_line("METRIC a x=1\nMETRIC b y=2\n"), None);
    let _ = BaseCacheResult::Solved;
}
