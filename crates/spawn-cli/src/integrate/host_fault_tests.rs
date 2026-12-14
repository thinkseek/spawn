use std::time::Duration;

use serde_json::json;

use super::host::{self, Class, Failure};

use super::{
    Mission, halt_reason, host_fault_backoff, host_fault_base, host_fault_fields, host_wait,
};

const REFUSED: &str = "connect to the test database: error connecting to server: Connection \
                           refused (os error 111)";

const CRASHED: &str = "called `Result::unwrap()` on an `Err` value: Error { kind: Db, cause: \
                           Some(DbError { severity: \"FATAL\", parsed_severity: Some(Fatal), \
                           code: SqlState(E57P02), message: \"terminating connection because \
                           of crash of another server process\" }) }";

const RECOVERING: &str = "db error: FATAL: the database system is in recovery mode";

const LOST_OID: &str = "called `Result::unwrap()` on an `Err` value: Database(\"db error: \
                            ERROR: could not open relation with OID 16421\")";

const LOST_CACHE: &str = "db error: ERROR: cache lookup failed for relation 16388";

const ASSERTION: &str = "assertion `left == right` failed: the landing moved main";

const NOTE: &str = "note: run with `RUST_BACKTRACE=1` environment variable to display a \
                        backtrace";

/// What gate.sh prints around check-tests.sh's output when it rejects
/// the candidate for it: the stages before, the section's opening line,
/// the check's lines (`| `-prefixed), the stage that closes it and the
/// verdict.
fn gate_output(lines: &[&str]) -> String {
    let mut log = String::from(
        "== candidate: build\n| build: ok\n| stage gate ok 900ms candidate: build\n\
             | == regression: check-tests.sh must still pass\n",
    );
    for line in lines {
        log.push_str("| ");
        log.push_str(line);
        log.push('\n');
    }
    log.push_str(
        "| stage gate rejected 1200ms regression: check-tests.sh must still pass\n\
             | gate time: base 0 s, candidate 1 s, setup 0 s, total 1 s\n\
             {\"verdict\":\"rejected\",\"reason\":\"regression: check-tests.sh fails on the \
             candidate\"}\n",
    );
    log
}

/// One failing test as cargo prints it and the excerpt keeps it.
fn panic_lines<'a>(test: &'a str, message: &[&'a str]) -> Vec<String> {
    let mut lines = vec![
        format!("---- {test} stdout ----"),
        String::new(),
        format!("thread '{test}' panicked at crates/spawn-postgres/tests/common/mod.rs:31:10:"),
    ];
    lines.extend(message.iter().map(ToString::to_string));
    lines.push(NOTE.to_string());
    lines.push("--".to_string());
    lines
}

fn output_of(lines: &[String]) -> String {
    gate_output(&lines.iter().map(String::as_str).collect::<Vec<_>>())
}

fn failure(test: &str, message: &str) -> Failure {
    Failure {
        test: test.to_string(),
        message: message.to_string(),
    }
}

fn tests_of(failures: &[Failure]) -> Vec<&str> {
    failures
        .iter()
        .map(|failure| failure.test.as_str())
        .collect()
}

/// The owner's form: the FAILED lines are the failures, all of them,
/// even though the excerpt after them was cut after the first.
#[test]
fn the_failed_lines_win_over_a_cut_excerpt() {
    let mut lines = vec![
        format!("FAILED api::tests::claims_in_order: {REFUSED}"),
        format!("FAILED control::tests::the_fold_replays: {CRASHED}"),
        format!("FAILED stalls::tests::delivery_is_measured_from_its_record: {RECOVERING}"),
    ];
    lines.extend(panic_lines("api::tests::claims_in_order", &[REFUSED]));
    let failures = host::check_tests_failures(&output_of(&lines));
    assert_eq!(
        failures,
        [
            failure("api::tests::claims_in_order", REFUSED),
            failure("control::tests::the_fold_replays", CRASHED),
            failure(
                "stalls::tests::delivery_is_measured_from_its_record",
                RECOVERING
            ),
        ]
    );
    // check-tests.sh puts the panic's location before the message.
    let located = gate_output(&[
        "FAILED merges::tests::a_conflict: crates/spawn-cli/src/merges.rs:12:5: boom",
        "FAILED sources::tests::empty:",
    ]);
    assert_eq!(
        host::check_tests_failures(&located),
        [
            failure(
                "merges::tests::a_conflict",
                "crates/spawn-cli/src/merges.rs:12:5: boom"
            ),
            failure("sources::tests::empty", ""),
        ]
    );
}

/// Today's form, several test binaries: each binary's failures, its
/// summary and cargo's error line between them.
#[test]
fn the_excerpt_names_the_failures_of_several_binaries() {
    let mut lines = Vec::new();
    lines.extend(panic_lines(
        "sources::tests::lists_every_source",
        &[REFUSED],
    ));
    lines.push(
        "test result: FAILED. 41 passed; 1 failed; 0 ignored; 0 measured; finished in 3.02s"
            .to_string(),
    );
    lines.push("error: test failed, to rerun pass `-p spawn-cli --bin spawn`".to_string());
    lines.push("--".to_string());
    // Rust 1.88 on names the thread's id too.
    lines.extend([
        "---- a_gate_verdict_lands_only_on_its_revision stdout ----".to_string(),
        "thread 'a_gate_verdict_lands_only_on_its_revision' (2794460) panicked at \
             tests/control.rs:9:9:"
            .to_string(),
        CRASHED.to_string(),
        NOTE.to_string(),
    ]);
    lines.extend(panic_lines(
        "objective_tasks_keep_their_history",
        &[RECOVERING],
    ));
    lines.push("test result: FAILED. 20 passed; 2 failed; 0 ignored".to_string());
    lines.push("error: 2 targets failed:".to_string());
    let failures = host::check_tests_failures(&output_of(&lines));
    assert_eq!(
        tests_of(&failures),
        [
            "sources::tests::lists_every_source",
            "a_gate_verdict_lands_only_on_its_revision",
            "objective_tasks_keep_their_history"
        ]
    );
    assert_eq!(failures[1].message, CRASHED);
    assert!(
        failures
            .iter()
            .all(|failure| host::classify(&failure.message) == Class::Connection)
    );
}

/// `cargo test` as Rust 1.95 prints it (thread ids, an `Error:` test),
/// through check-tests.sh in both of its forms: the FAILED lines name all
/// three; the excerpt, cut by grep, shows the two panics only.
#[test]
fn real_cargo_output_reads_in_both_forms() {
    let owners = [
        "FAILED tests::asserted: src/lib.rs:6:21: assertion `left == right` failed: the \
             landing moved main",
        "FAILED tests::returns: Error: \"db error: FATAL: the database system is in recovery \
             mode\"",
        "FAILED tests::refused: src/lib.rs:4:98: connect to the test database: \"error \
             connecting to server: Connection refused (os error 111)\"",
    ];
    let excerpt = [
        "tests::asserted --- FAILED",
        "tests::returns --- FAILED",
        "tests::refused --- FAILED",
        "",
        "failures:",
        "",
        "---- tests::asserted stdout ----",
        "",
        "thread 'tests::asserted' (2819485) panicked at src/lib.rs:6:21:",
        "assertion `left == right` failed: the landing moved main",
        "  left: 1",
        " right: 2",
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
        "",
        "--",
        "thread 'tests::refused' (2819487) panicked at src/lib.rs:4:98:",
        "connect to the test database: \"error connecting to server: Connection refused (os \
             error 111)\"",
        "",
        "",
        "failures:",
        "    tests::asserted",
        "--",
        "test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; \
             finished in 0.00s",
        "",
        "error: test failed, to rerun pass `--lib`",
    ];
    let both: Vec<&str> = owners.iter().chain(excerpt.iter()).copied().collect();
    let failures = host::check_tests_failures(&gate_output(&both));
    assert_eq!(
        tests_of(&failures),
        ["tests::asserted", "tests::returns", "tests::refused"]
    );
    let classes: Vec<Class> = failures
        .iter()
        .map(|failure| host::classify(&failure.message))
        .collect();
    assert_eq!(classes, [Class::Work, Class::Connection, Class::Connection]);
    let failures = host::check_tests_failures(&gate_output(&excerpt));
    assert_eq!(tests_of(&failures), ["tests::asserted", "tests::refused"]);
    assert_eq!(
        failures[0].message,
        "assertion `left == right` failed: the landing moved main\n  left: 1\n right: 2"
    );
    assert_eq!(host::classify(&failures[1].message), Class::Connection);
}

/// Every connection pattern makes a failure the host's, in any case,
/// with no log needed; a database error is not one.
#[test]
fn every_connection_pattern_is_the_hosts() {
    assert_eq!(host::CONNECTION_ERRORS.len(), 12);
    for pattern in host::CONNECTION_ERRORS {
        for message in [
            format!("connect to the test database: {pattern} (os error 111)"),
            format!(
                "called `Result::unwrap()`: {}",
                pattern.to_ascii_uppercase()
            ),
        ] {
            assert_eq!(host::classify(&message), Class::Connection, "{message}");
            let line = format!("FAILED api::tests::one: {message}");
            let fault =
                host::host_fault(host::CHECK_TESTS_REGRESSION, &gate_output(&[&line]), || {
                    panic!("connection errors need no log")
                })
                .unwrap_or_else(|| panic!("{pattern}: not a host fault"));
            assert_eq!(fault.evidence(), "failures");
            assert!(fault.crash.is_empty());
            assert_eq!(fault.failures_value()[0]["class"], "connection");
        }
    }
    assert_eq!(host::classify(LOST_OID), Class::Database);
    assert_eq!(host::classify(LOST_CACHE), Class::Database);
    assert_eq!(host::classify(ASSERTION), Class::Work);
    assert_eq!(host::classify("test timed out after 60s"), Class::Work);
}

fn at(text: &str) -> i64 {
    spawn_core::ingest::utc_ms(text).expect("a time")
}

/// The test database's log as postgres writes it: an old crash, then
/// one at 01:46:58.017 UTC.
fn server_log() -> String {
    [
        "2026-11-06 00:46:58.000 UTC [1] LOG:  server process (PID 311) was terminated by \
             signal 11: Segmentation fault",
        "2026-11-06 00:46:58.000 UTC [1] LOG:  terminating any other active server processes",
        "2026-11-06 01:40:00.000 UTC [77] ERROR:  relation \"x\" does not exist",
        "2026-11-06 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was terminated by \
             signal 11: Segmentation fault",
        "2026-11-06 01:46:58.017 UTC [1] DETAIL:  Failed process was running: select 1",
        "2026-11-06 01:46:58.018 UTC [1] LOG:  terminating any other active server processes",
        "2026-11-06 01:46:58.020 UTC [1] LOG:  all server processes terminated; reinitializing",
        "\tcontinued statement text that was terminated by signal 9",
    ]
    .join("\n")
}

/// Database errors that are no connection errors are the host's only
/// with a crash in the test database's log within the gate's window
/// (give or take a second): one an hour before keeps the rejection.
#[test]
fn database_errors_are_the_hosts_only_with_a_crash_in_the_window() {
    let log = server_log();
    let crash = host::crash_lines(&log, at("2026-11-06T01:46:40Z"), at("2026-11-06T01:47:10Z"));
    assert_eq!(crash.len(), 3, "{crash:?}");
    assert!(crash[0].contains("(PID 4242) was terminated by signal 11"));
    assert!(crash[2].contains("all server processes terminated; reinitializing"));
    let output = gate_output(&[
        &format!("FAILED merges::tests::a_conflict_is_recorded: {LOST_OID}"),
        &format!("FAILED sources::tests::lists_every_source: {LOST_CACHE}"),
        &format!("FAILED api::tests::claims_in_order: {REFUSED}"),
    ]);
    let reason = host::CHECK_TESTS_REGRESSION;
    let fault = host::host_fault(reason, &output, || crash.clone()).expect("a host fault");
    assert_eq!(fault.evidence(), "server_log");
    assert_eq!(fault.crash, crash);
    let classes: Vec<serde_json::Value> = fault
        .failures_value()
        .as_array()
        .expect("failures")
        .iter()
        .map(|failure| failure["class"].clone())
        .collect();
    assert_eq!(
        classes,
        [json!("database"), json!("database"), json!("connection")]
    );

    // The gate ran an hour after the old crash, and before the new one.
    let before = host::crash_lines(&log, at("2026-11-06T01:30:00Z"), at("2026-11-06T01:46:57Z"));
    assert!(before.is_empty(), "{before:?}");
    assert_eq!(host::host_fault(reason, &output, || before.clone()), None);
    // Today's form, the same.
    let mut today = panic_lines("merges::tests::a_conflict_is_recorded", &[LOST_OID]);
    today.extend(panic_lines(
        "sources::tests::lists_every_source",
        &[LOST_CACHE],
    ));
    assert_eq!(host::host_fault(reason, &output_of(&today), Vec::new), None);
    assert!(host::host_fault(reason, &output_of(&today), || crash.clone()).is_some());

    // A second of slack on either side of the measured window, no more.
    let started = at("2026-11-06T01:46:59.020Z");
    assert_eq!(host::crash_lines(&log, started, started + 5000).len(), 1);
    assert!(host::crash_lines(&log, started + 1, started + 5000).is_empty());
    let ended = at("2026-11-06T01:46:57.017Z");
    assert_eq!(host::crash_lines(&log, ended - 5000, ended).len(), 1);
    assert!(host::crash_lines(&log, ended - 5000, ended - 1).is_empty());
}

fn with_host_faults(faults: u32, task: Option<i64>, due: Option<i64>) -> Mission {
    serde_json::from_value(json!({
        "id": 1, "gate": "/g", "accept": "gate", "gate_rejections": 2, "gate_aborts": 2,
        "gate_host_faults": faults, "gate_host_task": task, "gate_host_due_ms": due,
    }))
    .expect("a mission")
}

/// 5 minutes after the first host fault in a row, doubled after each,
/// at most an hour; the first is a setting.
#[test]
fn host_faults_back_off_doubling_to_an_hour() {
    let base = host_fault_base(None);
    assert_eq!(base, Duration::from_mins(5));
    let minutes: Vec<u64> = (0..=7)
        .map(|faults| host_fault_backoff(base, faults).as_secs() / 60)
        .collect();
    assert_eq!(minutes, [0, 5, 10, 20, 40, 60, 60, 60]);
    assert_eq!(
        host_fault_backoff(base, u32::MAX),
        Duration::from_hours(1),
        "no overflow"
    );
    assert_eq!(host_fault_base(Some("5")), Duration::from_secs(5));
    assert_eq!(host_fault_base(Some(" 30 ")), Duration::from_secs(30));
    for bad in ["", "0", "-5", "1.5", "five"] {
        assert_eq!(host_fault_base(Some(bad)), base, "{bad:?}");
    }
    let short = Duration::from_secs(5);
    assert_eq!(host_fault_backoff(short, 1), Duration::from_secs(5));
    assert_eq!(host_fault_backoff(short, 2), Duration::from_secs(10));
}

/// The task waits until the recorded due time, read from the mission's
/// fold; another task, or no run, does not wait.
#[test]
fn a_host_fault_holds_its_task_until_its_due_time() {
    let due = 10_000_000;
    let waiting = with_host_faults(1, Some(4), Some(due));
    assert_eq!(
        host_wait(&waiting, 4, due - 4_500),
        Some(Duration::from_millis(4_500))
    );
    assert_eq!(host_wait(&waiting, 4, due), None, "due: judged again");
    assert_eq!(host_wait(&waiting, 4, due + 1), None);
    assert_eq!(host_wait(&waiting, 5, 0), None, "another task's");
    assert_eq!(
        host_wait(&with_host_faults(0, Some(4), Some(due)), 4, 0),
        None,
        "the run ended"
    );
    assert_eq!(host_wait(&with_host_faults(2, Some(4), None), 4, 0), None);
}

fn connection_fault() -> host::HostFault {
    host::host_fault(
        host::CHECK_TESTS_REGRESSION,
        &gate_output(&[
            &format!("FAILED api::tests::claims_in_order: {REFUSED}"),
            &format!("FAILED control::tests::the_fold_replays: {CRASHED}"),
        ]),
        Vec::new,
    )
    .expect("a host fault")
}

/// The record: the reason naming the evidence, the failures, the count,
/// the backoff, and `escalate` at the second in a row only.
#[test]
fn a_host_fault_escalates_only_at_the_second_in_a_row() {
    let fault = connection_fault();
    let escalations: Vec<bool> = (1..=5)
        .map(|faults| {
            host_fault_fields(&fault, faults, Duration::from_secs(5), "log")["escalate"]
                .as_bool()
                .expect("escalate")
        })
        .collect();
    assert_eq!(escalations, [false, true, false, false, false]);
    let fields = host_fault_fields(&fault, 1, Duration::from_mins(5), "the gate's log");
    assert_eq!(
        fields["reason"],
        "host fault: every failure check-tests.sh printed (2) is a connection error to the \
             test database; not a verdict on the work, judged again in 5 min"
    );
    assert_eq!(fields["evidence"], "failures");
    assert_eq!(fields["host_faults"], 1);
    assert_eq!(fields["backoff_ms"], 300_000);
    assert_eq!(fields["log"], "the gate's log");
    assert!(fields.get("crash").is_none() && fields.get("due_ms").is_none());
    assert_eq!(
        fields["failures"][0],
        json!({"test": "api::tests::claims_in_order", "message": REFUSED,
               "class": "connection"})
    );

    // By the log: the crash lines named, the first in the reason.
    let crash = vec![
        "2026-11-06 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was \
                          terminated by signal 11: Segmentation fault"
            .to_string(),
    ];
    let fault = host::host_fault(
        host::CHECK_TESTS_REGRESSION,
        &gate_output(&[&format!("FAILED merges::tests::a: {LOST_OID}\nwith more")]),
        || crash.clone(),
    )
    .expect("a host fault");
    let fields = host_fault_fields(&fault, 2, Duration::from_secs(10), "");
    assert_eq!(fields["evidence"], "server_log");
    assert_eq!(fields["crash"], json!(crash));
    assert_eq!(fields["escalate"], true);
    assert_eq!(fields["backoff_ms"], 10_000);
    assert!(
        fields["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with(
                "host fault: the test database's log shows a crash during the gate (2026-11-06 \
                 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was terminated by signal \
                 11"
            ) && reason
                .ends_with("is a database error; not a verdict on the work, judged again in 10 s")),
        "{fields}"
    );
    // A long message is bounded, its first line only.
    let long = "x".repeat(1000);
    assert_eq!(host::first_line(&format!("{long}\nsecond")).len(), 300);
}

/// No halt rule counts host faults, however many in a row.
#[test]
fn no_number_of_host_faults_halts_a_mission() {
    for faults in [1, 2, 3, 10, 1000, u32::MAX] {
        let mission = with_host_faults(faults, Some(4), Some(0));
        assert_eq!(halt_reason(&mission, 7), None, "{faults}");
    }
}

/// The reason and the note's first line of the record of a rejection for
/// `reason`, with gate output `log`.
fn rejected(reason: &str, log: &str) -> (String, String) {
    let record = super::rejected_fields(reason, log);
    let note = record["note"].as_str().unwrap_or_default();
    (
        record["reason"].as_str().unwrap_or_default().to_string(),
        note.lines().next().unwrap_or_default().to_string(),
    )
}

#[test]
fn a_check_tests_rejection_names_each_failed_test() {
    let log = gate_output(&[
        "FAILED bb::alpha::adds_up: assertion failed",
        "FAILED bb::beta::keeps_order: left != right",
    ]);
    let (reason, note) = rejected(host::CHECK_TESTS_REGRESSION, &log);
    let expected = "check-tests.sh failed: bb::alpha::adds_up; check-tests.sh failed: \
                    bb::beta::keeps_order (regression: check-tests.sh fails on the candidate)";
    assert_eq!(reason, expected);
    assert_eq!(note, format!("The gate rejected this work: {expected}."));
    let record = super::rejected_fields(host::CHECK_TESTS_REGRESSION, &log);
    assert_eq!(record["log"], json!(log));
    assert!(record["note"].as_str().unwrap_or_default().contains(
        "{\"verdict\":\"rejected\",\"reason\":\"regression: check-tests.sh fails on the \
             candidate\"}"
    ));
}

#[test]
fn a_check_tests_rejection_names_five_tests_and_counts_the_rest() {
    let lines: Vec<String> = (1..=7)
        .map(|n| format!("FAILED bb::t::case_{n}: boom"))
        .collect();
    let (reason, _) = rejected(host::CHECK_TESTS_REGRESSION, &output_of(&lines));
    let named: Vec<String> = (1..=5)
        .map(|n| format!("check-tests.sh failed: bb::t::case_{n}"))
        .collect();
    assert_eq!(
        reason,
        format!(
            "{}; and 2 more (regression: check-tests.sh fails on the candidate)",
            named.join("; ")
        )
    );
}

/// What gate.sh prints when a scenario's run decides a rejection: a build,
/// the sections before (each with its stage line), the deciding section's
/// opening line, its lines, its stage line and the closing total.
fn scenario_output(before: &[&str], phase: &str, scenario: &str, lines: &[&str]) -> String {
    let mut all: Vec<String> = [
        "== candidate: build",
        "| build: ok",
        "| stage gate ok 900ms candidate: build",
    ]
    .iter()
    .chain(before)
    .map(ToString::to_string)
    .collect();
    all.push(format!("| == {phase}: {scenario} must pass"));
    all.extend(lines.iter().map(|line| format!("| {line}")));
    all.push(format!(
        "| stage gate rejected 2323ms {phase}: {scenario} must pass"
    ));
    all.push("| stage gate rejected 5000ms total".to_string());
    all.push(
        "{\"verdict\":\"rejected\",\"reason\":\"scenario fails on the candidate\"}".to_string(),
    );
    all.push(String::new());
    all.join("\n")
}

#[test]
fn a_quoted_check_is_masked_and_cut() {
    let token = "ghp_169madeup0123456789abcdefghijklmnopqrs";
    let password = "hunter169hunter169";
    let line = format!(
        "blackbox: (3) curl -H 'Authorization: Bearer {token}' failed with PGPASSWORD={password} set"
    );
    let reason = "regression: 092.sh fails on the candidate";
    let log = scenario_output(&[], "regression", "092.sh", &[&line]);
    let record = super::rejected_fields(reason, &log);
    for text in [&record["reason"], &record["failed"]["first"]] {
        let text = text.as_str().unwrap_or_default();
        assert!(text.contains("[redacted]"), "{text}");
        assert!(!text.contains(token) && !text.contains(password), "{text}");
    }
    let accents = "é".repeat(500);
    let cut = scenario_output(
        &[],
        "regression",
        "093.sh",
        &[&format!("blackbox: {accents}")],
    );
    let checks = host::rejected_checks(&cut).unwrap_or_else(|| panic!("no check"));
    assert_eq!(checks.first, "é".repeat(host::CHECK_CHARS));
    assert_eq!(checks.first.chars().count(), 200);
    assert_eq!(checks.count, 1);
}
