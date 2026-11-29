#![cfg(test)]

use super::{BaseDisagrees, FakeGate, GateFailure, path_only};

// --- objective 033: a base that disagrees with itself ------------------

/// The gate's own pair for a scenario that exited 1 and then 0 on the
/// base, as scripts/rsi/gate.sh prints it, inside a log.
const DISAGREES_PAIR: &str = "| == base: 011.sh\n\
     | 011: covered within 10 s, delivered within 30 s, no churn\n\
     | 011.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts\n\
     | stage gate aborted 66871ms base: 011.sh again (unsolved needs two runs that agree)\n";

/// The gate's timing line, after the pair.
const GATE_TIME_LINE: &str = "| gate time: base 141 s (2 scenario runs, 19 results from the cache), candidate 0 s, \
     setup 244 s (exports, socket scan, static checks), total 385 s\n";

/// A gate that prints `output` on stdout, then runs `status`.
fn printing_gate(output: &str, status: &str) -> FakeGate {
    FakeGate::new(&format!("cat <<'GATE'\n{output}GATE\n{status}\n"))
}

#[test]
fn the_pair_at_the_end_of_stdout_is_a_base_that_disagrees() {
    let gate = printing_gate(DISAGREES_PAIR, "exit 4");
    let Err(GateFailure::BaseDisagrees {
        scenario,
        setup_s,
        log,
    }) = gate.judge(&path_only())
    else {
        panic!("the pair with exit 4 is a base that disagrees");
    };
    assert_eq!(scenario, "011.sh");
    assert_eq!(setup_s, None, "no timing line: no setup");
    assert!(log.contains("| 011.sh exited 1, then 0"), "{log}");

    // Its `| gate time:` line may follow the pair, and nothing else.
    let gate = printing_gate(&format!("{DISAGREES_PAIR}{GATE_TIME_LINE}"), "exit 4");
    let Err(GateFailure::BaseDisagrees {
        scenario, setup_s, ..
    }) = gate.judge(&path_only())
    else {
        panic!("the pair with its timing line");
    };
    assert_eq!((scenario.as_str(), setup_s), ("011.sh", Some(244)));

    // The gate's own `| base runs:` phase line may sit between the pair
    // and its timing line: the gate printed one on 2026-11-08 05:02 and
    // none on 2026-11-06 14:43, and both are its own.
    let runs = "| base runs: 17 in 139 s, 5 at a time (their own time: 576 s)\n";
    for trailing in [
        runs.to_string(),
        format!("{runs}{GATE_TIME_LINE}"),
        format!("{GATE_TIME_LINE}{runs}"),
    ] {
        let gate = printing_gate(&format!("{DISAGREES_PAIR}{trailing}"), "exit 4");
        let Err(GateFailure::BaseDisagrees {
            scenario, setup_s, ..
        }) = gate.judge(&path_only())
        else {
            panic!("{trailing:?} is the gate's own trailing line");
        };
        assert_eq!(scenario, "011.sh");
        assert_eq!(
            setup_s,
            if trailing.contains("gate time") {
                Some(244)
            } else {
                None
            },
            "{trailing:?}"
        );
    }

    // Stderr lines after it say nothing about the pair.
    let gate = printing_gate(
        &format!("{DISAGREES_PAIR}{GATE_TIME_LINE}"),
        "echo '! 011: a line on stderr' >&2; exit 4",
    );
    let Err(GateFailure::BaseDisagrees {
        scenario, setup_s, ..
    }) = gate.judge(&path_only())
    else {
        panic!("stderr after the pair is no part of it");
    };
    assert_eq!((scenario.as_str(), setup_s), ("011.sh", Some(244)));
}

#[test]
fn the_setup_is_read_from_the_timing_line_or_left_out() {
    let pair = |times: &str| super::base_disagrees(&format!("{DISAGREES_PAIR}{times}"));
    assert_eq!(
        pair(""),
        Some(BaseDisagrees {
            scenario: "011.sh".to_string(),
            setup_s: None,
        })
    );
    for (seconds, want) in [("0", 0), ("29", 29), ("244", 244), ("1417", 1417)] {
        let line =
            format!("| gate time: base 1 s, candidate 0 s, setup {seconds} s (x), total 2 s\n");
        assert_eq!(
            pair(&line).map(|found| found.setup_s),
            Some(Some(want)),
            "setup {seconds} s"
        );
    }
    // A timing line without a setup says nothing: no field.
    assert_eq!(
        pair("| gate time: base 1 s, candidate 0 s, total 2 s\n").map(|found| found.setup_s),
        Some(None)
    );
}

#[test]
fn a_nested_gates_copy_of_the_line_is_not_it() {
    // A scenario of the gate ran a gate of its own, whose output the
    // outer gate prefixes again: `| | …`. It names the inner scenario,
    // and is not the outer gate's own pair.
    let nested = "| | 102.sh exited 1, then 0 on the base: a harness error, not a verdict; \
                  the gate aborts\n\
                  | | stage gate aborted 5ms base: 102.sh again (unsolved needs two runs that \
                  agree)\n";
    let mut output = String::from(DISAGREES_PAIR);
    output.push_str(nested);
    // The nested copy first, the gate's own pair last: the outer one.
    let mut reordered = String::from(nested);
    reordered.push_str(DISAGREES_PAIR);
    assert_eq!(
        super::base_disagrees(&reordered).map(|found| found.scenario),
        Some("011.sh".to_string())
    );
    // The nested copy alone, at the end, is nobody's pair.
    let mut alone = String::from("| == base: 011.sh\n");
    alone.push_str(nested);
    assert_eq!(super::base_disagrees(&alone), None);
    let gate = printing_gate(&alone, "exit 4");
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::Aborted { .. })
    ));
}

#[test]
fn anything_after_the_pair_is_not_it() {
    // A line after the pair, even a harmless one: the gate's stdout does
    // not end with its own pair.
    for tail in [
        "| == candidate: build\n",
        "| gate time: base 1 s, candidate 0 s, setup 2 s (x), total 3 s\n| == more\n",
        "| stage gate ok 5ms candidate: build\n",
    ] {
        let output = format!("{DISAGREES_PAIR}{tail}");
        assert_eq!(super::base_disagrees(&output), None, "{tail:?}");
        let gate = printing_gate(&output, "exit 4");
        assert!(
            matches!(gate.judge(&path_only()), Err(GateFailure::Aborted { .. })),
            "{tail:?}"
        );
    }
    // The pair is two lines: the first alone, or with another name in
    // the second, is no pair.
    assert_eq!(
        super::base_disagrees(
            "| 011.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate \
             aborts\n"
        ),
        None
    );
    assert_eq!(
        super::base_disagrees(
            "| 011.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate \
             aborts\n\
             | stage gate aborted 5ms base: 012.sh again (unsolved needs two runs that agree)\n"
        ),
        None
    );
}

#[test]
fn another_harness_error_on_the_base_stays_an_abort() {
    // `exited 2`, `1, then 2`, `1, then 3`: real harness errors.
    for said in [
        "011.sh exited 2 on the base: a harness error, not a verdict; the gate aborts",
        "011.sh exited 1, then 2 on the base: a harness error, not a verdict; the gate aborts",
        "011.sh exited 1, then 3 on the base: a harness error, not a verdict; the gate aborts",
        "011.sh exited 1 on the base: a harness error, not a verdict; the gate aborts",
    ] {
        let output = format!(
            "| == base: 011.sh\n| {said}\n\
             | stage gate aborted 5ms base: 011.sh again (unsolved needs two runs that agree)\n"
        );
        assert_eq!(super::base_disagrees(&output), None, "{said}");
        let gate = printing_gate(&output, "exit 4");
        let Err(GateFailure::Aborted { log, .. }) = gate.judge(&path_only()) else {
            panic!("{said} is an abort");
        };
        assert!(log.contains("011.sh"), "{log}");
    }
}

#[test]
fn the_pair_with_another_exit_status_is_no_host_fault() {
    let parent = std::env::temp_dir();
    // 0 (a verdict, or none), 1, 3 and a signal: each an abort.
    for status in ["exit 0", "exit 1", "exit 3", "kill -9 $$"] {
        let gate = printing_gate(&format!("{DISAGREES_PAIR}{GATE_TIME_LINE}"), status);
        assert!(
            matches!(
                gate.judge_room(&path_only(), &parent, Some(u64::MAX)),
                Err(GateFailure::Aborted { .. })
            ),
            "{status}"
        );
    }
    // 5 is the no-room exit: with no room measured, it is an abort; the
    // pair says nothing.
    let gate = printing_gate(&format!("{DISAGREES_PAIR}{GATE_TIME_LINE}"), "exit 5");
    assert!(matches!(
        gate.judge_room(&path_only(), &parent, Some(u64::MAX)),
        Err(GateFailure::Aborted { .. })
    ));
}

#[test]
fn the_pair_with_a_readable_no_room_fact_is_no_room() {
    // Exit 5 with its fact is the gate's no-room fact, whatever it
    // printed before: the first of the two host facts wins.
    let gate = FakeGate::new(&format!(
        "cat <<'GATE'\n{DISAGREES_PAIR}GATE\n\
         echo '{{\"no_room\":true,\"free_kb\":2097152,\"min_gb\":10,\"tmpdir\":\"/data/tmp\"}}' \
         >\"$SPAWN_GATE_VERDICT\"\n\
         exit 5\n"
    ));
    assert!(matches!(
        gate.judge(&path_only()),
        Err(GateFailure::NoRoom { .. })
    ));
}
