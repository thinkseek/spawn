#![cfg(test)]

use super::{FakeGate, GateHost, GateRequest, LoadPolicy, PrivateDirectory, path_only};
use std::path::Path;
use std::time::Duration;

#[test]
fn extract_failing_tests_and_decide_names_failing_tests() {
    use std::os::unix::process::ExitStatusExt as _;
    let run = super::Run {
        status: std::process::ExitStatus::from_raw(0),
        stdout: "running 2 tests\ntest alpha_passes ... ok\ntest beta_fails ... FAILED\n\
                 not ok 2 - gamma_tap\n"
            .to_string(),
        stderr: String::new(),
    };
    let verdict = super::decide(
        &run,
        Some(r#"{"verdict":"rejected","reason":"check-tests.sh failed"}"#),
    )
    .expect("verdict");
    assert!(!verdict.accepted);
    assert!(verdict.reason.contains("beta_fails"), "{}", verdict.reason);
    assert!(verdict.reason.contains("gamma_tap"), "{}", verdict.reason);
}

#[test]
fn extract_failing_tests_and_decide_strips_gate_and_stderr_prefixes() {
    use std::os::unix::process::ExitStatusExt as _;
    let run = super::Run {
        status: std::process::ExitStatus::from_raw(0),
        stdout: "| FAILED api::tests::one: boom\n\
                 | | test nested_unit_fail ... FAILED\n\
                 | not ok 3 - nested_tap_fail\n"
            .to_string(),
        stderr: "| FAILED stderr_prefixed_two: bang\n".to_string(),
    };
    let extracted = super::extract_failing_tests(&format!(
        "{}\n! | FAILED stderr_prefixed_two: bang\n",
        run.stdout
    ));
    assert_eq!(
        extracted,
        vec![
            "api::tests::one",
            "nested_unit_fail",
            "nested_tap_fail",
            "stderr_prefixed_two",
        ]
    );
    let verdict = super::decide(
        &run,
        Some(r#"{"verdict":"rejected","reason":"check-tests.sh failed"}"#),
    )
    .expect("verdict");
    assert!(!verdict.accepted);
    assert!(
        verdict.reason.contains("api::tests::one"),
        "{}",
        verdict.reason
    );
    assert!(
        verdict.reason.contains("stderr_prefixed_two"),
        "{}",
        verdict.reason
    );

    let regression_run = super::Run {
        status: std::process::ExitStatus::from_raw(0),
        stdout: "| FAILED api::tests::one: error connecting to server: Connection refused (os error 111)\n"
            .to_string(),
        stderr: String::new(),
    };
    let regression_verdict = super::decide(
        &regression_run,
        Some(r#"{"verdict":"rejected","reason":"regression: check-tests.sh fails on the candidate"}"#),
    )
    .expect("regression verdict");
    assert!(!regression_verdict.accepted);
    assert_eq!(
        regression_verdict.reason,
        "regression: check-tests.sh fails on the candidate"
    );
    assert_eq!(
        super::extract_failing_tests(&regression_verdict.output),
        vec!["api::tests::one"]
    );
}

#[test]
fn judge_with_load_identifies_pipe_prefixed_deterministic_and_flaky_failures() {
    let state_dir = PrivateDirectory::create().expect("state");
    let counter = state_dir.path().join("count");
    let det_gate = FakeGate::new(
        "echo '| FAILED deterministic_prefixed_test: assert eq'\n\
         echo '{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let dir = PrivateDirectory::create().expect("parent");
    let policy = super::LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 10,
        max_backoff_attempts: 1,
        max_load_retries: 1,
    };
    let host = super::GateHost {
        parent: dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| Some(28.0),
        sleep: &|_| {},
        policy,
    };
    let det_script = det_gate.script();
    let det_req = super::GateRequest {
        gate: &det_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let det = super::judge_with_load(
        &host,
        &det_req,
        &path_only(),
        Duration::from_secs(30),
        &mut seen,
    )
    .expect("pipe-prefixed identical failure must reject deterministically");
    assert!(!det.accepted);
    assert!(
        det.reason.contains("deterministic_prefixed_test"),
        "{}",
        det.reason
    );

    let flake_gate = FakeGate::new(&format!(
        "n=0\n\
         [ -f \"{c}\" ] && n=$(cat \"{c}\")\n\
         n=$((n + 1))\n\
         echo \"$n\" >\"{c}\"\n\
         if [ \"$n\" -eq 1 ]; then\n\
             echo '| FAILED flake_alpha: transient'\n\
         else\n\
             echo '| FAILED flake_beta: transient'\n\
         fi\n\
         echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"\n",
        c = counter.display()
    ));
    let flake_script = flake_gate.script();
    let flake_req = super::GateRequest {
        gate: &flake_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen2 = None;
    let err = super::judge_with_load(
        &host,
        &flake_req,
        &path_only(),
        Duration::from_secs(30),
        &mut seen2,
    )
    .expect_err("diverging pipe-prefixed failures under high load must yield CannotJudge");
    assert!(
        matches!(err, super::GateFailure::CannotJudge { .. }),
        "unexpected failure variant: {err:?}"
    );
}

#[test]
fn judge_with_load_never_masks_deterministic_unit_test_failure_under_high_load() {
    let gate = FakeGate::new(
        "echo 'test broken_invariant ... FAILED'\n\
         echo '{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let dir = PrivateDirectory::create().expect("parent");
    let sleeps = std::cell::RefCell::new(Vec::new());
    let policy = super::LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 50,
        max_backoff_attempts: 1,
        max_load_retries: 1,
    };
    let host = super::GateHost {
        parent: dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| Some(28.0),
        sleep: &|d| sleeps.borrow_mut().push(d),
        policy,
    };
    let gate_script = gate.script();
    let req = super::GateRequest {
        gate: &gate_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let verdict = super::judge_with_load(
        &host,
        &req,
        &path_only(),
        Duration::from_secs(30),
        &mut seen,
    )
    .expect("deterministic failure must return rejected verdict, not CannotJudge");
    assert!(!verdict.accepted);
    assert!(
        verdict.reason.contains("broken_invariant"),
        "{}",
        verdict.reason
    );
    assert!(!sleeps.borrow().is_empty());
}

#[test]
fn judge_with_load_recovers_transient_load_flake_with_serial_retry() {
    let state_dir = PrivateDirectory::create().expect("state");
    let counter = state_dir.path().join("count");
    let gate = FakeGate::new(&format!(
        "n=0\n\
         [ -f \"{c}\" ] && n=$(cat \"{c}\")\n\
         n=$((n + 1))\n\
         echo \"$n\" >\"{c}\"\n\
         if [ \"$n\" -eq 1 ]; then\n\
             echo 'Test timed out in 5000ms'\n\
             echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"\n\
         else\n\
             [ \"${{SPAWN_GATE_JOBS-}}\" = \"1\" ] || exit 1\n\
             echo '{{\"verdict\":\"accepted\",\"reason\":\"passed\"}}' >\"$SPAWN_GATE_VERDICT\"\n\
         fi\n",
        c = counter.display()
    ));
    let mut env = path_only();
    env.push(("SPAWN_GATE_JOBS".to_string(), "4".to_string()));
    let policy = super::LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 10,
        max_backoff_attempts: 1,
        max_load_retries: 1,
    };
    let host = super::GateHost {
        parent: state_dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| Some(25.0),
        sleep: &|_| {},
        policy,
    };
    let gate_script = gate.script();
    let req = super::GateRequest {
        gate: &gate_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let verdict = super::judge_with_load(&host, &req, &env, Duration::from_secs(30), &mut seen)
        .expect("serial retry should pass and avoid false rejection");
    assert!(verdict.accepted);
    assert_eq!(verdict.flakes, ["check-tests.sh"]);
    assert!(verdict.output.contains("recovered on serial retry"));
}

#[test]
fn judge_with_load_reclassifies_sustained_load_timeout_as_cannot_judge() {
    let gate = FakeGate::new(
        "echo 'Test timed out in 5000ms'\n\
         echo '{\"verdict\":\"rejected\",\"reason\":\"scenario 023.sh failed: timed out\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let dir = PrivateDirectory::create().expect("parent");
    let policy = super::LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 10,
        max_backoff_attempts: 1,
        max_load_retries: 1,
    };
    let host = super::GateHost {
        parent: dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| Some(30.0),
        sleep: &|_| {},
        policy,
    };
    let gate_script = gate.script();
    let req = super::GateRequest {
        gate: &gate_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let Err(super::GateFailure::CannotJudge {
        scenario,
        log,
        load_sensitive,
    }) = super::judge_with_load(
        &host,
        &req,
        &path_only(),
        Duration::from_secs(30),
        &mut seen,
    )
    else {
        panic!("sustained timeout under high load must classify as CannotJudge");
    };
    assert_eq!(scenario, "023.sh");
    assert_eq!(load_sensitive, ["023.sh"]);
    assert!(log.contains("load-sensitive failure persisted"));
}

#[test]
fn judge_with_load_preflight_backoff_waits_for_load_to_drop_without_clamping() {
    let gate = FakeGate::new(
        "if [ \"${SPAWN_GATE_JOBS-}\" != \"4\" ]; then\n\
             echo '{\"verdict\":\"rejected\",\"reason\":\"clamped unnecessarily\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         else\n\
             echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         fi\n",
    );
    let dir = PrivateDirectory::create().expect("parent");
    let calls = std::cell::Cell::new(0_usize);
    let policy = super::LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 25,
        max_backoff_attempts: 2,
        max_load_retries: 1,
    };
    let host = super::GateHost {
        parent: dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| {
            let n = calls.get();
            calls.set(n + 1);
            Some(if n == 0 { 24.0 } else { 2.0 })
        },
        sleep: &|_| {},
        policy,
    };
    let mut env = path_only();
    env.push(("SPAWN_GATE_JOBS".to_string(), "4".to_string()));
    let gate_script = gate.script();
    let req = super::GateRequest {
        gate: &gate_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let verdict = super::judge_with_load(&host, &req, &env, Duration::from_secs(30), &mut seen)
        .expect("accepted");
    assert!(verdict.accepted, "{}", verdict.reason);
}

#[test]
fn judge_with_load_never_retries_deterministic_failure_under_normal_load() {
    let state_dir = PrivateDirectory::create().expect("state");
    let counter = state_dir.path().join("count");
    let gate = FakeGate::new(&format!(
        "n=0\n\
         [ -f \"{c}\" ] && n=$(cat \"{c}\")\n\
         echo $((n + 1)) >\"{c}\"\n\
         echo 'test unit_failure ... FAILED'\n\
         echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"\n",
        c = counter.display()
    ));
    let policy = super::LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 10,
        max_backoff_attempts: 2,
        max_load_retries: 2,
    };
    let host = super::GateHost {
        parent: state_dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| Some(1.5),
        sleep: &|_| panic!("normal load must not sleep"),
        policy,
    };
    let gate_script = gate.script();
    let req = super::GateRequest {
        gate: &gate_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let verdict = super::judge_with_load(
        &host,
        &req,
        &path_only(),
        Duration::from_secs(30),
        &mut seen,
    )
    .expect("rejected");
    assert!(!verdict.accepted);
    assert_eq!(
        std::fs::read_to_string(&counter).expect("count").trim(),
        "1"
    );
}

/// LOAD-SCOPE-01: the load guard's threshold scales by the core count of
/// the load sample's own scope. `/proc/loadavg` is system-wide (online
/// CPUs); a taskset/cpuset-pinned gate must not scale it by its affinity
/// count. The R4 campaign observed load1m 254 on a 192-core host while the
/// pinned gate's affinity was 9 (old threshold 2.0*9=18 → permanent false
/// high → silent second gate run → host_fault non-verdict).
#[test]
fn load_scope_01_threshold_uses_system_loadavg_core_domain() {
    let machine = LoadPolicy::from_env(|_name: &str| None, 192);
    assert_eq!(machine.max_load, Some(384.0), "2.0 per online core");
    assert!(
        !machine.is_high(Some(254.0)),
        "R4 peak load is not high in the machine domain"
    );

    // The old affinity-scoped construction is the bug, pinned as the contrast.
    let pinned_affinity = LoadPolicy::from_env(|_name: &str| None, 9);
    assert_eq!(pinned_affinity.max_load, Some(18.0));
    assert!(pinned_affinity.is_high(Some(254.0)));

    // An explicit absolute override still wins over the ratio/domain math.
    let absolute = LoadPolicy::from_env(
        |name: &str| (name == "SPAWN_GATE_MAX_LOAD").then(|| "12.5".to_string()),
        192,
    );
    assert_eq!(absolute.max_load, Some(12.5));
    assert!(absolute.is_high(Some(254.0)));
}

/// End-to-end decision shape of LOAD-SCOPE-01 with the production-wired
/// policy (machine domain 192 → ceiling 384) and the observed cross-scope
/// load (254): a deterministic rejection runs the gate exactly once, with
/// no backoff sleep and no load retry — the false double run is gone.
#[test]
fn load_scope_01_pinned_shared_host_does_not_false_retry() {
    let state_dir = PrivateDirectory::create().expect("state");
    let counter = state_dir.path().join("count");
    let gate = FakeGate::new(&format!(
        "n=0\n\
         [ -f \"{c}\" ] && n=$(cat \"{c}\")\n\
         n=$((n + 1))\n\
         echo \"$n\" >\"{c}\"\n\
         echo '| FAILED load_scope_deterministic_test: assert eq'\n\
         echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"\n",
        c = counter.display()
    ));
    let dir = PrivateDirectory::create().expect("parent");
    let sleeps = std::cell::RefCell::new(Vec::new());
    let policy = LoadPolicy::from_env(|_name: &str| None, 192);
    let host = GateHost {
        parent: dir.path(),
        free_kb: &|_| Some(100 * 1_048_576),
        load_1m: &|| Some(254.0),
        sleep: &|d| sleeps.borrow_mut().push(d),
        policy,
    };
    let gate_script = gate.script();
    let req = GateRequest {
        gate: &gate_script,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    };
    let mut seen = None;
    let verdict = super::judge_with_load(
        &host,
        &req,
        &path_only(),
        Duration::from_secs(30),
        &mut seen,
    )
    .expect("deterministic rejection is a verdict, not a load fault");
    assert!(!verdict.accepted);
    assert!(
        verdict.reason.contains("load_scope_deterministic_test"),
        "{}",
        verdict.reason
    );
    assert_eq!(
        std::fs::read_to_string(&counter).expect("count").trim(),
        "1",
        "cross-scope load below the machine-domain ceiling must not retry"
    );
    assert!(
        sleeps.borrow().is_empty(),
        "no preflight/backoff sleep below the threshold: {:?}",
        sleeps.borrow()
    );
}
