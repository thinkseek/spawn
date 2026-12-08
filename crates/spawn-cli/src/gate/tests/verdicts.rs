#![cfg(test)]

use super::{CANNOT_JUDGE_FACT, FakeGate, GateFailure, path_only};

#[test]
fn empty_revisions_are_parameter_errors_before_the_gate_runs() {
    const RUST_WHITESPACE: [char; 25] = [
        '\u{0009}', '\u{000a}', '\u{000b}', '\u{000c}', '\u{000d}', '\u{0020}', '\u{0085}',
        '\u{00a0}', '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}',
        '\u{2005}', '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200a}', '\u{2028}',
        '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}',
    ];
    let gate = FakeGate::new("");
    let marker = gate.directory.path().join("ran");
    let script = format!("touch '{}'\nexit 3\n", marker.display());
    std::fs::write(gate.directory.path().join("gate.sh"), script).expect("gate");
    for parameter in ["base", "candidate"] {
        for value in
            std::iter::once(String::new()).chain(RUST_WHITESPACE.iter().map(char::to_string))
        {
            let (base, candidate) = if parameter == "base" {
                (value.as_str(), "candidate")
            } else {
                ("base", value.as_str())
            };
            let judged = gate.judge_revisions(base, candidate);
            assert!(
                matches!(judged, Err(GateFailure::Parameter(ref reason)) if reason.contains(parameter)),
                "{parameter} {value:?}: {judged:?}"
            );
        }
    }
    assert!(!marker.exists(), "the gate script never ran");
    assert!(
        matches!(
            gate.judge_revisions("base", "no-such-ref"),
            Err(GateFailure::Aborted { .. })
        ),
        "a non-empty unresolved revision keeps its old abort class"
    );
}

/// A verdict names the checks that failed once and passed again
/// (`flakes`); only check names are kept, and a verdict without the key
/// (every gate before it) has none.
#[test]
fn a_verdict_names_its_flakes_and_keeps_only_check_names() {
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"accepted\",\"flakes\":[\"check-e2e.sh\",\"../x.sh\",\"007.sh\",3,\"check-tests.sh\"]}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert_eq!(verdict.flakes, ["check-e2e.sh", "check-tests.sh"]);
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"rejected\",\"reason\":\"r\",\"flakes\":[\"check-clippy.sh\"]}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert!(!verdict.accepted);
    assert_eq!(verdict.flakes, ["check-clippy.sh"]);
    let gate = FakeGate::new("echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n");
    assert!(gate.judge(&path_only()).expect("verdict").flakes.is_empty());
}

/// A verdict names the scenarios main is red on (`main_red_scenarios`):
/// scenario names only, never a check, a path or anything not a string;
/// a verdict without the key (every gate before it) names none.
#[test]
fn a_verdict_names_the_scenarios_main_is_red_on() {
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"accepted\",\"main_red_scenarios\":[\"046.sh\",\"../x.sh\",\"check-tests.sh\",3,\"a b.sh\",\"071.sh\"]}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert_eq!(verdict.main_red_scenarios, ["046.sh", "071.sh"]);
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"rejected\",\"reason\":\"r\",\"main_red_scenarios\":[\"013.sh\"]}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    assert_eq!(
        gate.judge(&path_only())
            .expect("verdict")
            .main_red_scenarios,
        ["013.sh"]
    );
    let gate = FakeGate::new("echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n");
    assert!(
        gate.judge(&path_only())
            .expect("verdict")
            .main_red_scenarios
            .is_empty()
    );
}

/// A verdict names its validator defects and the quarantined
/// regressions (gate.sh, "Three classes of a failing regression"):
/// script names only, a check's too; a fact on the candidate and the base
/// with the evidence `validator_defect` and a list is a validator defect,
/// and without the list the host fault it otherwise is.
#[test]
fn a_verdict_and_a_fact_name_the_validator_defects() {
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"accepted\",\"validator_defects\":[\"028.sh\",\"../x.sh\",3],\"quarantined\":[\"check-web.sh\",\"a b.sh\",\"031.sh\"]}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert_eq!(verdict.validator_defects, ["028.sh"]);
    assert_eq!(verdict.quarantined, ["check-web.sh", "031.sh"]);
    let fact = |list: &str| {
        format!(
            "echo '{{\"v\":1,\"host_fault\":true,\"scenario\":\"028.sh\",\"on\":\"candidate and base\",\"runs\":\"1, then 1\",\"reason\":\"r\",\"evidence\":\"validator_defect\"{list}}}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
        )
    };
    let judged = FakeGate::new(&fact(",\"validator_defects\":[\"028.sh\"]")).judge(&path_only());
    let Err(GateFailure::ValidatorDefect {
        scenario,
        runs,
        defects,
        ..
    }) = judged
    else {
        panic!("a validator defect: {judged:?}");
    };
    assert_eq!((scenario.as_str(), runs.as_str()), ("028.sh", "1, then 1"));
    assert_eq!(defects, ["028.sh"]);
    let judged = FakeGate::new(&fact("")).judge(&path_only());
    assert!(
        matches!(&judged, Err(GateFailure::HostFault { on, .. }) if on == "candidate and base"),
        "{judged:?}"
    );
    // Only on the candidate and the base: a fact on the base alone with
    // that evidence and a list is the base's host fault (rev-b N4).
    let on_base = fact(",\"validator_defects\":[\"028.sh\"]")
        .replace("\"on\":\"candidate and base\"", "\"on\":\"base\"");
    let judged = FakeGate::new(&on_base).judge(&path_only());
    assert!(
        matches!(&judged, Err(GateFailure::HostFault { on, .. }) if on == "base"),
        "{judged:?}"
    );
}

#[test]
fn the_verdict_file_after_a_clean_exit_is_the_verdict() {
    let gate = FakeGate::new(
        "echo '| == candidate: build'\n\
         echo '{\"verdict\":\"accepted\",\"metric\":\"METRIC x candidate=1\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         echo '{\"verdict\":\"accepted\",\"metric\":\"METRIC x candidate=1\"}'\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert!(verdict.accepted);
    assert_eq!(verdict.metric.as_deref(), Some("METRIC x candidate=1"));
    assert_eq!(
        verdict.output.matches("\"verdict\"").count(),
        1,
        "the verdict is recorded once: {}",
        verdict.output
    );
    assert!(verdict.output.trim_end().ends_with('}'));
}

#[test]
fn an_accepted_line_on_stdout_alone_is_no_verdict() {
    let gate = FakeGate::new("echo '{\"verdict\":\"accepted\"}'\n");
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::Aborted { reason, .. }) if reason.contains("no verdict")
    ));
}

#[test]
fn a_killed_gate_is_an_abort_whatever_it_wrote() {
    // The reviewer's forgery: an accepted verdict everywhere, then
    // SIGKILL before the gate finishes.
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         echo '{\"verdict\":\"accepted\"}'\n\
         kill -9 $$\n",
    );
    let Err(GateFailure::Aborted { reason, log }) = gate.judge(&path_only()) else {
        panic!("a signalled gate must abort");
    };
    assert!(reason.contains("signal"), "{reason}");
    assert!(log.contains("accepted"), "the log keeps what it printed");
}

#[test]
fn a_non_zero_exit_is_an_abort() {
    let gate =
        FakeGate::new("echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\nexit 1\n");
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::Aborted { reason, .. }) if reason.contains("exit status: 1")
    ));
}

/// A fact's version: v1 and none are read alike, whatever the fact;
/// another version is an abort that names it, never a verdict.
#[test]
fn a_fact_of_version_1_or_none_is_read_and_another_is_an_abort() {
    for verdict in [
        "{\"verdict\":\"accepted\"}",
        "{\"v\":1,\"verdict\":\"accepted\"}",
    ] {
        let gate = FakeGate::new(&format!(
            "echo '{verdict}' >\"$SPAWN_GATE_VERDICT\"\necho '{verdict}'\n"
        ));
        let verdict = gate.judge(&path_only()).expect("a verdict");
        assert!(verdict.accepted);
    }
    let versioned = CANNOT_JUDGE_FACT.replacen('{', "{\"v\":1,", 1);
    let gate = FakeGate::new(&format!(
        "echo '{versioned}' >\"$SPAWN_GATE_VERDICT\"\nexit 6\n"
    ));
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::CannotJudge { .. })
    ));
    let gate =
        FakeGate::new("echo '{\"v\":2,\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n");
    let Err(GateFailure::Aborted { reason, .. }) = gate.judge(&path_only()) else {
        panic!("version 2 is no verdict");
    };
    assert!(reason.contains("version 2"), "{reason}");
}

#[test]
fn the_file_outranks_stdout() {
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"rejected\",\"reason\":\"a \\\"quoted\\\" reason\"}' >\"$SPAWN_GATE_VERDICT\"\n\
         echo '{\"verdict\":\"accepted\"}'\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert!(!verdict.accepted);
    assert_eq!(verdict.reason, "a \"quoted\" reason");
}

#[test]
fn a_verdict_extracts_verified_tests_from_json_and_fallback_output() {
    let gate = FakeGate::new(
        "echo '{\"verdict\":\"accepted\",\"verified_tests\":[\"a::b\",\"bad space\",\"\",\"c::d\",\"a::b\"]}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let verdict = gate.judge(&path_only()).expect("verdict");
    assert_eq!(verdict.verified_tests, ["a::b", "c::d"]);

    let fallback = FakeGate::new(
        "echo 'VERIFIED_TESTS unit::one unit::two'\necho 'VERIFIED_TESTS bad/slash unit::three' >&2\necho '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let verdict = fallback.judge(&path_only()).expect("verdict");
    assert_eq!(verdict.verified_tests, ["unit::one", "unit::two"]);
}

#[test]
fn stdout_verified_tests_supports_3000_tests_with_compact_verdict_and_ignores_spoofs() {
    let gate = FakeGate::new("");
    let verified_lines_path = gate.directory.path().join("verified_lines.txt");
    let captured_verdict_path = gate.directory.path().join("captured_verdict.json");

    let expected: Vec<String> = (0..3000)
        .map(|i| format!("crate_pkg::mod_0::test_{i:04}"))
        .collect();
    let mut verified_lines = String::new();
    for chunk in expected.chunks(40) {
        verified_lines.push_str("VERIFIED_TESTS ");
        verified_lines.push_str(&chunk.join(" "));
        verified_lines.push('\n');
    }
    std::fs::write(&verified_lines_path, &verified_lines).expect("verified_lines");

    let compact_verdict = "{\"v\":1,\"verdict\":\"accepted\",\"passed\":[\"check-tests.sh\"],\"base\":\"base\",\"candidate\":\"candidate\"}";
    let script = format!(
        "echo '| VERIFIED_TESTS spoof::bar'\n\
         echo 'VERIFIED_TESTS spoof::err' >&2\n\
         cat '{}'\n\
         printf '%s\\n' '{compact_verdict}' >\"$SPAWN_GATE_VERDICT\"\n\
         cp \"$SPAWN_GATE_VERDICT\" '{}'\n\
         printf '%s\\n' '{compact_verdict}'\n",
        verified_lines_path.display(),
        captured_verdict_path.display(),
    );
    std::fs::write(gate.directory.path().join("gate.sh"), script).expect("gate");

    let verdict = gate.judge(&path_only()).expect("verdict");
    let captured = std::fs::read_to_string(&captured_verdict_path).expect("captured verdict");
    assert!(
        captured.len() < 1024,
        "verdict file must stay compact (< 1 KiB), got {} bytes",
        captured.len()
    );
    assert!(
        !captured.contains("verified_tests"),
        "verdict file must not splice verified_tests: {captured}"
    );
    assert!(verdict.accepted);
    assert_eq!(verdict.verified_tests.len(), 3000);
    assert_eq!(
        verdict.verified_tests.first().map(String::as_str),
        Some("crate_pkg::mod_0::test_0000")
    );
    assert_eq!(
        verdict.verified_tests.last().map(String::as_str),
        Some("crate_pkg::mod_0::test_2999")
    );
    assert_eq!(verdict.verified_tests, expected);
    assert!(
        !verdict.verified_tests.iter().any(|t| t.contains("spoof")),
        "prefixed stdout/stderr lines must not be extracted as VERIFIED_TESTS"
    );
    assert!(verdict.output.trim_end().ends_with('}'));
    assert_eq!(verdict.output.matches("\"verdict\"").count(), 1);
}
