#![cfg(test)]

use super::{CANNOT_JUDGE_FACT, FakeGate, GateFailure, path_only};
use std::time::Duration;

/// The gate's fact of a host fault (scripts/rsi/gate.sh `host_fault`).
const HOST_FAULT_FACT: &str = "{\"host_fault\":true,\"scenario\":\"012.sh\",\"on\":\"base\",\
     \"runs\":\"1, then 0\",\"reason\":\"012.sh exited 1, then 0 on the base\"}";

/// Main is red on a check: exit 6 with the gate's fact `on` `main`, a
/// check's name and its shared failures; believed only whole (a check's
/// name, a failure that names its test) and only with exit 6.
#[test]
fn exit_6_with_the_main_red_fact_is_main_red() {
    let fact = "{\"host_fault\":true,\"scenario\":\"check-tests.sh\",\"on\":\"main\",\
                \"runs\":\"1, then 1 on the candidate; 1, then 1 on the base\",\
                \"reason\":\"r\",\"failures\":[{\"test\":\"api::tests::one\",\
                \"message\":\"assertion failed\"},{\"test\":\"\",\"message\":\"x\"}]}";
    let gate = FakeGate::new(&format!(
        "echo '| == base: check-tests.sh'\necho '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
    ));
    let Err(GateFailure::MainRed {
        scenario,
        runs,
        failures,
        log,
    }) = gate.judge(&path_only())
    else {
        panic!("exit 6 with the red fact is main red");
    };
    assert_eq!(scenario, "check-tests.sh");
    assert_eq!(runs, "1, then 1 on the candidate; 1, then 1 on the base");
    assert_eq!(
        failures,
        [super::RedFailure {
            test: "api::tests::one".to_string(),
            message: "assertion failed".to_string()
        }],
        "a failure without its test is dropped"
    );
    assert!(log.contains("| == base: check-tests.sh"), "{log}");
    for wrong in [
        fact.replace("check-tests.sh", "011.sh"),
        fact.replace(
            "{\"test\":\"api::tests::one\",\"message\":\"assertion failed\"},",
            "",
        ),
        fact.replace("\"on\":\"main\"", "\"on\":\"mainline\""),
    ] {
        let gate = FakeGate::new(&format!(
            "echo '{wrong}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
        ));
        assert!(
            !matches!(gate.judge(&path_only()), Err(GateFailure::MainRed { .. })),
            "{wrong}"
        );
    }
    let gate = FakeGate::new(&format!("echo '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit 0\n"));
    assert!(
        !matches!(gate.judge(&path_only()), Err(GateFailure::MainRed { .. })),
        "only with exit 6"
    );
}

/// A base check that passed is seen whatever the gate ends with: a host
/// fault on another check, an exit with no fact of its own after the
/// gate's first word of it, a verdict; only as a check's name.
#[test]
fn a_passing_base_check_is_seen_whatever_the_gate_ends_with() {
    let fault = FakeGate::new(
        "echo '{\"host_fault\":true,\"scenario\":\"check-e2e.sh\",\"on\":\"candidate and base\",\"runs\":\"1, then 1 on the candidate; 1, then 1 on the base\",\"reason\":\"r\",\"base_check\":\"check-tests.sh\"}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
    );
    let (judged, seen) = fault.judge_seeing(&path_only());
    assert!(
        matches!(judged, Err(GateFailure::HostFault { .. })),
        "{judged:?}"
    );
    assert_eq!(seen.as_deref(), Some("check-tests.sh"));
    let aborted = FakeGate::new(
        "echo '{\"base_check\":\"check-tests.sh\",\"base\":\"b\",\"candidate\":\"c\"}' >\"$SPAWN_GATE_VERDICT\"\nexit 3\n",
    );
    let (judged, seen) = aborted.judge_seeing(&path_only());
    assert!(
        matches!(judged, Err(GateFailure::Aborted { .. })),
        "{judged:?}"
    );
    assert_eq!(seen.as_deref(), Some("check-tests.sh"));
    let accepted = FakeGate::new(
        "echo '{\"verdict\":\"accepted\",\"base_check\":\"check-tests.sh\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    assert_eq!(
        accepted.judge_seeing(&path_only()).1.as_deref(),
        Some("check-tests.sh")
    );
    for other in ["../check-tests.sh", "011.sh", ""] {
        let named_badly = FakeGate::new(&format!(
            "echo '{{\"verdict\":\"rejected\",\"reason\":\"r\",\"base_check\":\"{other}\"}}' >\"$SPAWN_GATE_VERDICT\"\n"
        ));
        assert_eq!(named_badly.judge_seeing(&path_only()).1, None, "{other}");
    }
    let without = FakeGate::new("echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n");
    assert_eq!(without.judge_seeing(&path_only()).1, None);
    // The integrator's wall clock kills the gate after the base check
    // passed: still seen.
    let killed = FakeGate::new(
        "echo '{\"base_check\":\"check-tests.sh\",\"base\":\"b\",\"candidate\":\"c\"}' >\"$SPAWN_GATE_VERDICT\"\nexec sleep 30\n",
    );
    let (judged, seen) = killed.judge_seeing_within(&path_only(), Duration::from_millis(500));
    assert!(matches!(judged, Err(GateFailure::Timeout)), "{judged:?}");
    assert_eq!(seen.as_deref(), Some("check-tests.sh"));
    let none = FakeGate::new("exit 3\n");
    assert_eq!(none.judge_seeing(&path_only()).1, None);
}

#[test]
fn exit_6_with_the_host_fault_fact_is_a_host_fault() {
    let gate = FakeGate::new(&format!(
        "echo '| == base: 012.sh'\necho '{HOST_FAULT_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
    ));
    let Err(GateFailure::HostFault {
        scenario,
        on,
        runs,
        reason,
        log,
        ..
    }) = gate.judge(&path_only())
    else {
        panic!("exit 6 with its fact is a host fault");
    };
    assert_eq!(
        (scenario.as_str(), on.as_str(), runs.as_str()),
        ("012.sh", "base", "1, then 0")
    );
    assert!(reason.contains("on the base"), "{reason}");
    assert!(
        log.contains("| == base: 012.sh"),
        "the gate's output: {log}"
    );
    let both = HOST_FAULT_FACT
        .replace("\"on\":\"base\"", "\"on\":\"candidate and base\"")
        .replace("012.sh", "check-e2e.sh");
    let gate = FakeGate::new(&format!("echo '{both}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"));
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::HostFault { on, .. }) if on == "candidate and base"
    ));
}

/// A sandbox that never started its command (gate.sh): `on` `sandbox`,
/// believed with its evidence and only with it.
#[test]
fn a_sandbox_that_never_started_is_a_host_fault_with_its_evidence() {
    let fact = HOST_FAULT_FACT
        .replace("\"on\":\"base\"", "\"on\":\"sandbox\"")
        .replace("\"runs\":\"1, then 0\"", "\"runs\":\"never started\"")
        .replace(
            '}',
            ",\"evidence\":\"sandbox_never_started\",\"tree\":\"base\"}",
        );
    let gate = FakeGate::new(&format!("echo '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"));
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::HostFault { on, runs, tree, .. })
            if on == "sandbox" && runs == "never started" && tree == Some(super::SandboxTree::Base)
    ));
    for wrong in [
        fact.replace(",\"evidence\":\"sandbox_never_started\"", ""),
        fact.replace("sandbox_never_started", "gate"),
        fact.replace(",\"tree\":\"base\"", ""),
        fact.replace("\"tree\":\"base\"", "\"tree\":\"elsewhere\""),
    ] {
        let gate = FakeGate::new(&format!(
            "echo '{wrong}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
        ));
        assert!(
            matches!(gate.judge(&path_only()), Err(GateFailure::Aborted { .. })),
            "{wrong}"
        );
    }
}

/// The gate's own test server that did not start (gate.sh
/// `start_server`): `on` `test server`, believed with its evidence and a
/// start of `gate` or `candidate`, and only with them.
#[test]
fn a_test_server_that_never_started_is_a_host_fault_with_its_evidence() {
    let fact = HOST_FAULT_FACT
        .replace("\"scenario\":\"012.sh\"", "\"scenario\":\"test server\"")
        .replace("\"on\":\"base\"", "\"on\":\"test server\"")
        .replace("\"runs\":\"1, then 0\"", "\"runs\":\"never started\"")
        .replace(
            '}',
            ",\"evidence\":\"test_server_never_started\",\"tree\":\"candidate\"}",
        );
    for (tree, expected) in [
        ("candidate", super::SandboxTree::Candidate),
        ("gate", super::SandboxTree::Gate),
    ] {
        let fact = fact.replace("\"tree\":\"candidate\"", &format!("\"tree\":\"{tree}\""));
        let gate = FakeGate::new(&format!("echo '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"));
        assert!(
            matches!(
                gate.judge(&path_only()),
                Err(GateFailure::HostFault { on, runs, tree, .. })
                    if on == "test server" && runs == "never started" && tree == Some(expected)
            ),
            "{fact}"
        );
    }
    for wrong in [
        fact.replace(",\"evidence\":\"test_server_never_started\"", ""),
        fact.replace("test_server_never_started", "sandbox_never_started"),
        fact.replace(",\"tree\":\"candidate\"", ""),
        fact.replace("\"tree\":\"candidate\"", "\"tree\":\"base\""),
    ] {
        let gate = FakeGate::new(&format!(
            "echo '{wrong}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
        ));
        assert!(
            matches!(gate.judge(&path_only()), Err(GateFailure::Aborted { .. })),
            "{wrong}"
        );
    }
}

#[test]
fn the_host_fault_fact_counts_only_whole_and_with_exit_6() {
    // Another status, the fact on stdout only, or a fact that names no
    // scenario, an unknown place, or a verdict too: an abort, which is
    // what a gate that dies is.
    let cases = [
        format!("echo '{HOST_FAULT_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 4\n"),
        format!("echo '{HOST_FAULT_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 0\n"),
        format!("echo '{HOST_FAULT_FACT}'\nexit 6\n"),
        "exit 6\n".to_string(),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            HOST_FAULT_FACT.replace("\"scenario\":\"012.sh\"", "\"scenario\":\"\"")
        ),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            HOST_FAULT_FACT.replace("\"on\":\"base\"", "\"on\":\"candidate\"")
        ),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            HOST_FAULT_FACT.replace('{', "{\"verdict\":\"accepted\",")
        ),
    ];
    for script in cases {
        assert!(
            matches!(
                FakeGate::new(&script).judge(&path_only()),
                Err(GateFailure::Aborted { .. })
            ),
            "{script}"
        );
    }
}

#[test]
fn exit_6_with_the_cannot_judge_fact_is_no_verdict() {
    let gate = FakeGate::new(&format!(
        "echo \"gate: cannot judge this objective's scenario here (029.sh); not a verdict\" \
         >&2\n\
         echo '{CANNOT_JUDGE_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
    ));
    let Err(GateFailure::CannotJudge {
        scenario,
        log,
        load_sensitive,
    }) = gate.judge(&path_only())
    else {
        panic!("cannot judge is its own outcome");
    };
    assert_eq!(scenario, "029.sh");
    assert!(load_sensitive.is_empty(), "{load_sensitive:?}");
    assert!(
        log.contains("! gate: cannot judge this objective's scenario here (029.sh)"),
        "{log}"
    );
}

/// gate.sh's like-for-like fact (sync/design-gate-like-for-like.md):
/// cannot_judge with `load_sensitive`, each entry naming its scenario.
/// The integrator's bound reads those names; an entry that names no
/// scenario file is dropped, and a fact without the list has none.
#[test]
fn a_load_sensitive_fact_names_its_scenarios() {
    let fact = "{\"v\":1,\"cannot_judge\":true,\"scenario\":\"099.sh\",\"runs\":\"1, then 1 at 4 at a time, then 0 alone on the candidate; 0, then 0 on the base, run now\",\"reason\":\"load-sensitive on the candidate: x\",\"load_sensitive\":[{\"scenario\":\"099.sh\",\"runs\":\"r\",\"base\":\"b\",\"solo_ms\":1,\"base_ms\":[2,3]},{\"scenario\":\"not a name\"},{\"runs\":\"r\"}]}";
    let gate = FakeGate::new(&format!("echo '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"));
    let Err(GateFailure::CannotJudge {
        scenario,
        load_sensitive,
        ..
    }) = gate.judge(&path_only())
    else {
        panic!("cannot judge is its own outcome");
    };
    assert_eq!(scenario, "099.sh");
    assert_eq!(load_sensitive, ["099.sh"]);
}

#[test]
fn the_cannot_judge_fact_counts_only_whole_and_with_exit_6() {
    // Another status, the fact on stdout only, a fact that names no
    // scenario or one that could not be a file name, the flag false, or
    // a verdict too: an abort. (A `host_fault` fact stays a host fault:
    // it is the batch's, classified first.)
    let cases = [
        format!("echo '{CANNOT_JUDGE_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 0\n"),
        format!("echo '{CANNOT_JUDGE_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 4\n"),
        format!("echo '{CANNOT_JUDGE_FACT}'\nexit 6\n"),
        "exit 6\n".to_string(),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            CANNOT_JUDGE_FACT.replace("\"scenario\":\"029.sh\"", "\"scenario\":\"\"")
        ),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            CANNOT_JUDGE_FACT.replace("\"029.sh\"", "\"029 sh\"")
        ),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            CANNOT_JUDGE_FACT.replace(":true", ":false")
        ),
        format!(
            "echo '{}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n",
            CANNOT_JUDGE_FACT.replace('{', "{\"verdict\":\"accepted\",")
        ),
    ];
    for script in cases {
        assert!(
            matches!(
                FakeGate::new(&script).judge(&path_only()),
                Err(GateFailure::Aborted { .. })
            ),
            "{script}"
        );
    }
}
