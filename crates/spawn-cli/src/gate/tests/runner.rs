#![cfg(test)]

use super::{FakeGate, GateFailure, path_only};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The gate runs through the runner (gate v2 step 2): its environment
/// reaches it whole (a quote, a dollar, a space) from a file the runner
/// removes, never from the runner's command line; its outcome is the
/// files the runner wrote. A runner that dies before it writes the
/// status is an abort that says so, never a verdict.
#[test]
fn the_gate_runs_through_the_runner_and_its_outcome_is_files() {
    let tricky = "it's \"q\" $HOME a\\b";
    let gate = FakeGate::new(
        "[ \"$TRICKY\" = \"$EXPECTED\" ] || { echo \"got [$TRICKY]\" >&2; exit 3; }\n\
         d=$(dirname \"$SPAWN_GATE_VERDICT\")\n\
         [ ! -e \"$d/env\" ] || { echo 'the env file is still there' >&2; exit 3; }\n\
         ! tr '\\0' ' ' </proc/$PPID/cmdline | grep -q TRICKY || { echo 'on the command line' >&2; exit 3; }\n\
         echo '{\"v\":1,\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let mut env = path_only();
    env.push(("TRICKY".to_string(), tricky.to_string()));
    env.push(("EXPECTED".to_string(), tricky.to_string()));
    let verdict = gate.judge(&env).expect("a verdict");
    assert!(verdict.accepted);

    let gate = FakeGate::new("echo 'its last words'\nkill -KILL $PPID\nsleep 0.2\n");
    let Err(GateFailure::Aborted { reason, log }) = gate.judge(&path_only()) else {
        panic!("a runner that died is no verdict");
    };
    assert!(
        log.contains("the gate's status was not written"),
        "{reason}: {log}"
    );
    assert!(log.contains("its last words"), "{log}");

    let bad = vec![("NOT-A-NAME".to_string(), "x".to_string())];
    assert!(matches!(
        FakeGate::new("exit 0\n").judge(&bad),
        Err(GateFailure::Aborted { .. })
    ));

    // Lower-case names are the gate's own: the runner's files stay where
    // they are, and the gate sees the values it was given.
    let gate = FakeGate::new(
        "[ \"$d\" = /nowhere ] && [ \"$status\" = kept ] || { echo \"got [$d] [$status]\" >&2; exit 3; }\n\
         echo '{\"v\":1,\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let mut env = path_only();
    env.push(("d".to_string(), "/nowhere".to_string()));
    env.push(("status".to_string(), "kept".to_string()));
    let verdict = gate.judge(&env);
    assert!(
        verdict.as_ref().is_ok_and(|verdict| verdict.accepted),
        "{verdict:?}"
    );
    // The runner's own names are refused.
    let mut env = path_only();
    env.push(("spawn_runner_dir".to_string(), "/nowhere".to_string()));
    let refused = FakeGate::new("exit 0\n").judge(&env);
    assert!(
        matches!(&refused, Err(GateFailure::Aborted { reason, .. })
                 if reason.contains("one of the runner's own names")),
        "{refused:?}"
    );
}

/// Gate v2 step 2: a judging that runs gates in units runs each in a
/// transient unit of the user's systemd manager (here when one answers;
/// said and skipped otherwise). Its outcome is the runner's files, as a
/// child's is; its runner killed is a host fault `on` `runner`
/// (abandoned), never an abort or a verdict; its wall clock is a
/// timeout; a stop on its thread stops the unit and everything in it;
/// and no unit is left behind.
/// A gate whose runner is gone: with its directory still there and no
/// status, abandoned (a host fault `on` `runner`); with its directory
/// gone, reaped by the integrator that started it. A task adopter then
/// records an abort only when that integrator left no outcome; the store
/// deduplicates the normal case by judging id.
#[test]
fn a_gone_runner_is_abandoned_unless_its_directory_was_reaped() {
    let directory = std::env::temp_dir().join(format!("spawn-unit-reaped-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("directory");
    let run = super::UnitRun {
        unit: format!("spawn-gate-never-{}.service", std::process::id()),
        runner: None,
        started_ms: super::now_ms(),
        limit_s: 60,
    };
    let abandoned = super::wait_unit(&run, &directory);
    assert!(
        matches!(&abandoned, Err(GateFailure::HostFault { on, .. }) if on == "runner"),
        "{abandoned:?}"
    );
    std::fs::remove_dir_all(&directory).expect("reap it");
    let reaped = super::wait_unit(&run, &directory);
    assert!(matches!(reaped, Err(GateFailure::Reaped)), "{reaped:?}");
}

/// A runner.json read before its writer named the runner (its first
/// write names the unit alone) is no runner gone: while the unit runs,
/// its main process is the runner, and the gate's status is waited for.
#[test]
fn a_unit_whose_runner_is_not_named_yet_is_waited_for() {
    if !super::units_available() {
        eprintln!("no systemd user manager answers here: the unit gate is not tried");
        return;
    }
    let directory = std::env::temp_dir().join(format!("spawn-unit-unnamed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("directory");
    let unit = super::unit_name(&directory);
    let started = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            &format!("--unit={unit}"),
            "--",
            "/bin/sh",
            "-c",
            "sleep 1.5; echo 0 >\"$0/status.tmp\"; mv \"$0/status.tmp\" \"$0/status\"",
        ])
        .arg(&directory)
        .stdin(std::process::Stdio::null())
        .status()
        .expect("systemd-run");
    assert!(started.success(), "the unit started");
    let run = super::UnitRun {
        unit: unit.clone(),
        runner: None,
        started_ms: super::now_ms(),
        limit_s: 60,
    };
    let waited = super::wait_unit(&run, &directory);
    super::stop_unit(&unit);
    assert!(waited.is_ok(), "the status was waited for: {waited:?}");
    assert!(directory.join("status").exists());
    let _ = std::fs::remove_dir_all(&directory);
}

/// Each unit a test's gates noted in `units` (one name a line) is gone:
/// `expected` names, and none of them still listed by the manager.
fn assert_noted_units_gone(units: &Path, expected: usize) {
    let noted = std::fs::read_to_string(units).unwrap_or_default();
    let noted: Vec<&str> = noted.lines().filter(|unit| !unit.is_empty()).collect();
    assert_eq!(noted.len(), expected, "each gate noted its unit: {noted:?}");
    let left = Command::new("systemctl")
        .args([
            "--user",
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            "--",
        ])
        .args(&noted)
        .output()
        .expect("systemctl");
    let left = String::from_utf8_lossy(&left.stdout).trim().to_string();
    assert!(left.is_empty(), "units left: {left}");
}

#[test]
fn a_gate_in_a_unit_ends_with_its_files_and_leaves_no_unit() {
    if !super::units_available() {
        eprintln!("no systemd user manager answers here: the unit gate is not tried");
        return;
    }
    let root = std::env::temp_dir().join(format!("spawn-units-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("root");
    let judging = crate::integrate::judging::Judging::create(&root, &serde_json::json!({}), true)
        .expect("a judging");
    let note_unit = |result: &Result<super::Verdict, GateFailure>| format!("{result:?}");
    // Each gate notes its own unit (its cgroup names it), so the end
    // asks after this test's units alone: the suite's other tests run
    // units under the same pid beside it (P24).
    let units = root.join("units");
    let noted = |body: &str| {
        format!(
            "grep -o 'spawn-gate-[^/]*\\.service' /proc/self/cgroup | head -n 1 >>{}\n{body}",
            units.display()
        )
    };
    judging.run(|| {
        let accepted = FakeGate::new(&noted(
            "grep -q 'spawn-gate-' /proc/self/cgroup || { echo 'not in a unit' >&2; exit 3; }\n\
             [ -z \"${INVOCATION_ID-}\" ] || { echo 'the manager environment' >&2; exit 3; }\n\
             echo 'judged' \n\
             echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n",
        ))
        .judge(&path_only());
        let said = note_unit(&accepted);
        let verdict = accepted.expect(&said);
        assert!(verdict.accepted, "{said}");
        assert!(verdict.output.contains("judged"), "its stdout: {said}");

        let killed = FakeGate::new(&noted("echo 'its last words'\nkill -KILL $PPID\nsleep 5\n"))
            .judge(&path_only());
        let said = note_unit(&killed);
        let Err(GateFailure::HostFault { on, runs, log, .. }) = killed else {
            panic!("a runner killed is abandoned, a host fault: {said}");
        };
        assert_eq!((on.as_str(), runs.as_str()), ("runner", "no status"));
        assert!(log.contains("its last words"), "{log}");

        let gate = FakeGate::new(&noted("sleep 60\n"));
        let (late, _) = gate.judge_seeing_within(&path_only(), Duration::from_secs(2));
        let said = note_unit(&late);
        assert!(matches!(late, Err(GateFailure::Timeout)), "{said}");
    });
    // A stop on the thread stops the unit, and what it started.
    let marker = root.join("marker");
    let running = root.join("running");
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_flag = std::sync::Arc::clone(&flag);
    let body = noted(&format!(
        "(sleep 3; touch {}) & touch {}; sleep 60\n",
        marker.display(),
        running.display()
    ));
    let stopping = crate::integrate::judging::Judging::create(&root, &serde_json::json!({}), true)
        .expect("a judging");
    let gate = std::thread::spawn(move || {
        super::stop_with(thread_flag);
        stopping.run(|| FakeGate::new(&body).judge(&path_only()))
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while !running.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(running.exists(), "the gate started");
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let stopped = gate.join().expect("the gate's thread");
    assert!(
        matches!(&stopped, Err(GateFailure::Aborted { reason, .. }) if reason == super::STOPPED),
        "{stopped:?}"
    );
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        !marker.exists(),
        "what the gate started was stopped with its unit"
    );
    // No unit of this test's gates is left: the ones they noted, not
    // every unit of the process (the suite's other tests run theirs).
    assert_noted_units_gone(&units, 4);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_status_is_an_exit_code_or_a_signal() {
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(super::status_from("0\n").and_then(|s| s.code()), Some(0));
    assert_eq!(super::status_from("6").and_then(|s| s.code()), Some(6));
    assert_eq!(super::status_from("137").and_then(|s| s.signal()), Some(9));
    assert_eq!(super::status_from(""), None);
    assert_eq!(super::status_from("x"), None);
    assert_eq!(super::status_from("300"), None);
}
