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
const NOTE: &str = "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace";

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
         {\"verdict\":\"rejected\",\"reason\":\"regression: check-tests.sh fails on the candidate\"}\n",
    );
    log
}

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
    failures.iter().map(|f| f.test.as_str()).collect()
}

#[test]
fn check_tests_failure_parsing_and_connection_classification_contracts() {
    let mut lines = vec![
        format!("FAILED api::tests::claims_in_order: {REFUSED}"),
        format!("FAILED control::tests::the_fold_replays: {CRASHED}"),
        format!("FAILED stalls::tests::delivery_is_measured_from_its_record: {RECOVERING}"),
    ];
    lines.extend(panic_lines("api::tests::claims_in_order", &[REFUSED]));
    assert_eq!(
        host::check_tests_failures(&output_of(&lines)),
        [
            failure("api::tests::claims_in_order", REFUSED),
            failure("control::tests::the_fold_replays", CRASHED),
            failure(
                "stalls::tests::delivery_is_measured_from_its_record",
                RECOVERING
            ),
        ]
    );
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

    let mut multi = panic_lines("sources::tests::lists_every_source", &[REFUSED]);
    multi.extend([
        "test result: FAILED. 41 passed; 1 failed; 0 ignored; 0 measured; finished in 3.02s".into(),
        "error: test failed, to rerun pass `-p spawn-cli --bin spawn`".into(),
        "--".into(),
        "---- a_gate_verdict_lands_only_on_its_revision stdout ----".into(),
        "thread 'a_gate_verdict_lands_only_on_its_revision' (2794460) panicked at tests/control.rs:9:9:".into(),
        CRASHED.into(),
        NOTE.into(),
    ]);
    multi.extend(panic_lines(
        "objective_tasks_keep_their_history",
        &[RECOVERING],
    ));
    multi.extend([
        "test result: FAILED. 20 passed; 2 failed; 0 ignored".into(),
        "error: 2 targets failed:".into(),
    ]);
    let failures = host::check_tests_failures(&output_of(&multi));
    assert_eq!(
        tests_of(&failures),
        [
            "sources::tests::lists_every_source",
            "a_gate_verdict_lands_only_on_its_revision",
            "objective_tasks_keep_their_history",
        ]
    );
    assert_eq!(failures[1].message, CRASHED);
    assert!(
        failures
            .iter()
            .all(|f| host::classify(&f.message) == Class::Connection)
    );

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
                .unwrap();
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

#[test]
fn real_cargo_output_reads_in_both_forms() {
    let owners = [
        "FAILED tests::asserted: src/lib.rs:6:21: assertion `left == right` failed: the landing moved main",
        "FAILED tests::returns: Error: \"db error: FATAL: the database system is in recovery mode\"",
        "FAILED tests::refused: src/lib.rs:4:98: connect to the test database: \"error connecting to server: Connection refused (os error 111)\"",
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
        NOTE,
        "",
        "--",
        "thread 'tests::refused' (2819487) panicked at src/lib.rs:4:98:",
        "connect to the test database: \"error connecting to server: Connection refused (os error 111)\"",
        "",
        "",
        "failures:",
        "    tests::asserted",
        "--",
        "test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s",
        "",
        "error: test failed, to rerun pass `--lib`",
    ];
    let both: Vec<&str> = owners.iter().chain(&excerpt).copied().collect();
    let failures = host::check_tests_failures(&gate_output(&both));
    assert_eq!(
        tests_of(&failures),
        ["tests::asserted", "tests::returns", "tests::refused"]
    );
    let classes: Vec<Class> = failures
        .iter()
        .map(|f| host::classify(&f.message))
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

#[test]
fn database_errors_are_the_hosts_only_with_a_crash_in_the_window() {
    let at = |s: &str| spawn_core::ingest::utc_ms(s).unwrap();
    let log = [
        "2026-11-06 00:46:58.000 UTC [1] LOG:  server process (PID 311) was terminated by signal 11: Segmentation fault",
        "2026-11-06 00:46:58.000 UTC [1] LOG:  terminating any other active server processes",
        "2026-11-06 01:40:00.000 UTC [77] ERROR:  relation \"x\" does not exist",
        "2026-11-06 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was terminated by signal 11: Segmentation fault",
        "2026-11-06 01:46:58.017 UTC [1] DETAIL:  Failed process was running: select 1",
        "2026-11-06 01:46:58.018 UTC [1] LOG:  terminating any other active server processes",
        "2026-11-06 01:46:58.020 UTC [1] LOG:  all server processes terminated; reinitializing",
        "\tcontinued statement text that was terminated by signal 9",
    ]
    .join("\n");
    let crash = host::crash_lines(&log, at("2026-11-06T01:46:40Z"), at("2026-11-06T01:47:10Z"));
    assert_eq!(crash.len(), 3);
    assert!(crash[0].contains("(PID 4242) was terminated by signal 11"));
    assert!(crash[2].contains("all server processes terminated; reinitializing"));
    let output = gate_output(&[
        &format!("FAILED merges::tests::a_conflict_is_recorded: {LOST_OID}"),
        &format!("FAILED sources::tests::lists_every_source: {LOST_CACHE}"),
        &format!("FAILED api::tests::claims_in_order: {REFUSED}"),
    ]);
    let reason = host::CHECK_TESTS_REGRESSION;
    let fault = host::host_fault(reason, &output, || crash.clone()).unwrap();
    assert_eq!((fault.evidence(), &fault.crash), ("server_log", &crash));
    let classes: Vec<_> = fault
        .failures_value()
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["class"].clone())
        .collect();
    assert_eq!(
        classes,
        [json!("database"), json!("database"), json!("connection")]
    );

    let before = host::crash_lines(&log, at("2026-11-06T01:30:00Z"), at("2026-11-06T01:46:57Z"));
    assert!(before.is_empty());
    assert_eq!(host::host_fault(reason, &output, || before.clone()), None);
    let mut today = panic_lines("merges::tests::a_conflict_is_recorded", &[LOST_OID]);
    today.extend(panic_lines(
        "sources::tests::lists_every_source",
        &[LOST_CACHE],
    ));
    assert_eq!(host::host_fault(reason, &output_of(&today), Vec::new), None);
    assert!(host::host_fault(reason, &output_of(&today), || crash.clone()).is_some());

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
    .unwrap()
}

#[test]
fn host_fault_backoff_wait_escalation_and_mission_halt_contracts() {
    let base = host_fault_base(None);
    assert_eq!(base, Duration::from_mins(5));
    let minutes: Vec<u64> = (0..=7)
        .map(|f| host_fault_backoff(base, f).as_secs() / 60)
        .collect();
    assert_eq!(minutes, [0, 5, 10, 20, 40, 60, 60, 60]);
    assert_eq!(host_fault_backoff(base, u32::MAX), Duration::from_hours(1));
    assert_eq!(host_fault_base(Some("5")), Duration::from_secs(5));
    assert_eq!(host_fault_base(Some(" 30 ")), Duration::from_secs(30));
    for bad in ["", "0", "-5", "1.5", "five"] {
        assert_eq!(host_fault_base(Some(bad)), base, "{bad:?}");
    }
    let short = Duration::from_secs(5);
    assert_eq!(host_fault_backoff(short, 1), Duration::from_secs(5));
    assert_eq!(host_fault_backoff(short, 2), Duration::from_secs(10));

    let due = 10_000_000;
    let waiting = with_host_faults(1, Some(4), Some(due));
    assert_eq!(
        host_wait(&waiting, due - 4_500),
        Some(Duration::from_millis(4_500))
    );
    // Mission-wide host_wait: even when another task (e.g. task 5) is evaluated before `due`,
    // `host_wait` still holds the mission instead of letting task 5 bypass and overwrite `due_ms`.
    for (mission, now) in [
        (waiting.clone(), due),
        (waiting, due + 1),
        (with_host_faults(0, Some(4), Some(due)), 0),
        (with_host_faults(2, Some(4), None), 0),
    ] {
        assert_eq!(host_wait(&mission, now), None);
    }
    for faults in [1, 2, 3, 10, 1000, u32::MAX] {
        assert_eq!(
            halt_reason(&with_host_faults(faults, Some(4), Some(0)), 7),
            None
        );
    }
}

#[test]
fn host_fault_escalation_and_server_log_evidence_contracts() {
    let fault = host::host_fault(
        host::CHECK_TESTS_REGRESSION,
        &gate_output(&[
            &format!("FAILED api::tests::claims_in_order: {REFUSED}"),
            &format!("FAILED control::tests::the_fold_replays: {CRASHED}"),
        ]),
        Vec::new,
    )
    .unwrap();
    let esc: Vec<bool> = (1..=5)
        .map(|f| {
            host_fault_fields(&fault, f, Duration::from_secs(5), "log")["escalate"]
                .as_bool()
                .unwrap()
        })
        .collect();
    assert_eq!(esc, [false, true, false, false, false]);
    let fields = host_fault_fields(&fault, 1, Duration::from_mins(5), "the gate's log");
    assert_eq!(
        fields["reason"],
        "host fault: every failure check-tests.sh printed (2) is a connection error to the \
         test database; not a verdict on the work, judged again in 5 min"
    );
    assert_eq!(
        (
            &fields["evidence"],
            &fields["host_faults"],
            &fields["backoff_ms"],
            &fields["log"]
        ),
        (
            &json!("failures"),
            &json!(1),
            &json!(300_000),
            &json!("the gate's log")
        )
    );
    assert!(fields.get("crash").is_none() && fields.get("due_ms").is_none());
    assert_eq!(
        fields["failures"][0],
        json!({"test": "api::tests::claims_in_order", "message": REFUSED, "class": "connection"})
    );

    let crash = vec![
        "2026-11-06 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was terminated by signal 11: Segmentation fault".to_string(),
    ];
    let db_fault = host::host_fault(
        host::CHECK_TESTS_REGRESSION,
        &gate_output(&[&format!("FAILED merges::tests::a: {LOST_OID}\nwith more")]),
        || crash.clone(),
    )
    .unwrap();
    let fields = host_fault_fields(&db_fault, 2, Duration::from_secs(10), "");
    assert_eq!(
        (
            &fields["evidence"],
            &fields["crash"],
            &fields["escalate"],
            &fields["backoff_ms"]
        ),
        (
            &json!("server_log"),
            &json!(crash),
            &json!(true),
            &json!(10_000)
        )
    );
    assert!(fields["reason"].as_str().is_some_and(|r| {
        r.starts_with("host fault: the test database's log shows a crash during the gate (2026-11-06 01:46:58.017 UTC [1] LOG:  server process (PID 4242) was terminated by signal 11")
            && r.ends_with("is a database error; not a verdict on the work, judged again in 10 s")
    }));
    assert_eq!(
        host::first_line(&format!("{}\nsecond", "x".repeat(1000))).len(),
        300
    );
}

fn rejected(reason: &str, log: &str) -> (String, String) {
    let rec = super::rejected_fields(reason, log);
    let note = rec["note"].as_str().unwrap_or_default();
    (
        rec["reason"].as_str().unwrap_or_default().to_string(),
        note.lines().next().unwrap_or_default().to_string(),
    )
}

#[test]
fn check_tests_rejection_summary_truncation_and_redaction_contracts() {
    let log = gate_output(&[
        "FAILED bb::alpha::adds_up: assertion failed",
        "FAILED bb::beta::keeps_order: left != right",
    ]);
    let (reason, note) = rejected(host::CHECK_TESTS_REGRESSION, &log);
    let expected = "check-tests.sh failed: bb::alpha::adds_up; check-tests.sh failed: \
                    bb::beta::keeps_order (regression: check-tests.sh fails on the candidate)";
    assert_eq!(
        (reason.as_str(), note.as_str()),
        (
            expected,
            format!("The gate rejected this work: {expected}.").as_str()
        )
    );
    let rec = super::rejected_fields(host::CHECK_TESTS_REGRESSION, &log);
    assert_eq!(rec["log"], json!(log));
    assert!(rec["note"].as_str().unwrap().contains(
        r#"{"verdict":"rejected","reason":"regression: check-tests.sh fails on the candidate"}"#
    ));

    let lines: Vec<String> = (1..=7)
        .map(|n| format!("FAILED bb::t::case_{n}: boom"))
        .collect();
    let (capped, _) = rejected(host::CHECK_TESTS_REGRESSION, &output_of(&lines));
    let named: Vec<String> = (1..=5)
        .map(|n| format!("check-tests.sh failed: bb::t::case_{n}"))
        .collect();
    assert_eq!(
        capped,
        format!(
            "{}; and 2 more (regression: check-tests.sh fails on the candidate)",
            named.join("; ")
        )
    );

    let scenario_out = |scenario: &str, line: &str| {
        format!(
            "== candidate: build\n| build: ok\n| stage gate ok 900ms candidate: build\n\
             | == regression: {scenario} must pass\n| {line}\n\
             | stage gate rejected 2323ms regression: {scenario} must pass\n\
             | stage gate rejected 5000ms total\n\
             {{\"verdict\":\"rejected\",\"reason\":\"scenario fails on the candidate\"}}\n"
        )
    };
    let (token, password) = (
        concat!("ghp_", "169madeup0123456789abcdef"),
        "hunter169hunter169",
    );
    let line = format!(
        "blackbox: (3) curl -H 'Authorization: Bearer {token}' failed with PGPASSWORD={password} set"
    );
    let rec = super::rejected_fields(
        "regression: 092.sh fails on the candidate",
        &scenario_out("092.sh", &line),
    );
    for text in [&rec["reason"], &rec["failed"]["first"]] {
        let s = text.as_str().unwrap_or_default();
        assert!(
            s.contains("[redacted]") && !s.contains(token) && !s.contains(password),
            "{s}"
        );
    }
    let cut = scenario_out("093.sh", &format!("blackbox: {}", "é".repeat(500)));
    let checks = host::rejected_checks(&cut).unwrap();
    assert_eq!(checks.first, "é".repeat(host::CHECK_CHARS));
    assert_eq!((checks.first.chars().count(), checks.count), (200, 1));
}

#[test]
fn multi_task_mission_host_and_room_wait_prevent_ping_pong() {
    let due = 10_000_000_i64;
    let task_b: super::Task = serde_json::from_value(json!({
        "id": 1886,
        "agent_id": "agent_b",
        "session_id": "session_b",
        "state": "reported",
    }))
    .unwrap();
    let host_mission: Mission = serde_json::from_value(json!({
        "id": 1,
        "gate": "/g",
        "accept": "gate",
        "now_ms": due - 3_600_000,
        "gate_host_faults": 5,
        "gate_host_task": 1885,
        "gate_host_due_ms": due,
    }))
    .unwrap();
    let held = super::gate_wait(&host_mission, &task_b);
    assert!(
        matches!(held, Some((super::Wait::HostFault, _))),
        "task 1886 must be held by task 1885's mission host_fault backoff, got {held:?}"
    );

    let room_mission: Mission = serde_json::from_value(json!({
        "id": 1,
        "gate": "/g",
        "accept": "gate",
        "now_ms": 1_000 + 60_000,
        "gate_room_task": 1885,
        "gate_room_since_ms": 1_000,
        "gate_room_last_ms": 1_000,
        "gate_room_waits": 1,
        "gate_room_escalated": false,
    }))
    .unwrap();
    let room_held = super::gate_wait(&room_mission, &task_b);
    assert!(
        matches!(room_held, Some((super::Wait::Room, _))),
        "task 1886 must be held by task 1885's mission room backoff, got {room_held:?}"
    );
}

#[test]
fn mission_halt_fence_settlement_never_strikes_on_host_or_main_red() {
    use spawn_core::verified::mission_halt_fence::{
        SpawnMissionHaltFenceSettlementKind as SettlementKind,
        spawn_mission_halt_fence_halt_strike_increments as halt_strike_increments,
    };

    let base_mission: Mission = serde_json::from_value(json!({
        "id": 1, "gate": "/g", "accept": "gate", "gate_aborts": 2,
    }))
    .unwrap();

    // HostFault, MainRed, CannotJudge, MemoryLimit, ValidatorDefect, BaseDisagrees,
    // NoRoom, and offline registry gap NEVER increment gate_aborts strikes.
    let non_striking_failures = [
        crate::gate::GateFailure::HostFault {
            scenario: "dependencies".into(),
            on: "base".into(),
            runs: "1".into(),
            reason: "the gate cargo registry is missing flate2 v1.2.0 required by the locked dependency graph".into(),
            tree: None,
            log: String::new(),
        },
        crate::gate::GateFailure::MainRed {
            scenario: "check-tests.sh".into(),
            runs: "1, then 1 on the base".into(),
            failures: vec![],
            log: String::new(),
        },
        crate::gate::GateFailure::CannotJudge {
            scenario: "dependencies".into(),
            log: String::new(),
            load_sensitive: vec![],
        },
        crate::gate::GateFailure::MemoryLimit {
            scope: "gate".into(),
            memory_high: 1,
            memory_max: 2,
            oom_kills: 1,
            memory_peak: None,
            log: String::new(),
        },
        crate::gate::GateFailure::ValidatorDefect {
            scenario: "001.sh".into(),
            runs: "1".into(),
            reason: "defect".into(),
            defects: vec!["001.sh".into()],
            log: String::new(),
        },
        crate::gate::GateFailure::BaseDisagrees {
            scenario: "001.sh".into(),
            setup_s: None,
            log: String::new(),
        },
        crate::gate::GateFailure::NoRoom {
            short: crate::gate::Shortfall::Memory { available_mb: 100, min_mb: 512 },
            log: String::new(),
        },
    ];
    for failure in &non_striking_failures {
        let kind = super::settlement_kind_for_failure(failure);
        assert_ne!(kind, SettlementKind::CandidateAborted, "{failure:?}");
        assert_eq!(halt_strike_increments(2, kind), 2, "{failure:?}");
    }
    assert_eq!(
        super::settlement_kind_for_failure(&non_striking_failures[0]),
        SettlementKind::OfflineRegistryGap
    );
    assert_eq!(
        super::settlement_kind_for_failure(&non_striking_failures[1]),
        SettlementKind::MainRed
    );

    for (verdict, fields) in [
        ("host_fault", json!({"evidence": super::verdicts::MAIN_RED})),
        (
            "host_fault",
            json!({"reason": "the gate cargo registry is missing flate2 v1.2.0"}),
        ),
        ("no_room", json!({})),
        ("stale", json!({})),
        ("unknown_verdict", json!({})),
    ] {
        assert_eq!(
            super::fence_settlement_verdict(&base_mission, verdict, &fields),
            (verdict, 2)
        );
    }

    let abort_failure = crate::gate::GateFailure::Aborted {
        reason: "gate exited 2".into(),
        log: String::new(),
    };
    assert_eq!(
        super::settlement_kind_for_failure(&abort_failure),
        SettlementKind::CandidateAborted
    );
    assert_eq!(
        super::fence_settlement_verdict(&base_mission, "aborted", &json!({})),
        ("aborted", 3)
    );
}

#[test]
fn remote_required_abort_settles_as_host_fault_without_striking() {
    use spawn_core::verified::mission_halt_fence::SpawnMissionHaltFenceSettlementKind as SettlementKind;
    let base_mission: Mission = serde_json::from_value(json!({
        "id": 1, "gate": "/g", "accept": "gate", "gate_aborts": 2,
    }))
    .unwrap();
    let reason = format!(
        "{}: node n252 gave no verdict",
        super::remote::REMOTE_REQUIRED
    );
    let remote_req_failure = crate::gate::GateFailure::Aborted {
        reason: reason.clone(),
        log: String::new(),
    };
    assert_eq!(
        super::settlement_kind_for_failure(&remote_req_failure),
        SettlementKind::HostFault
    );
    assert_eq!(
        super::fence_settlement_verdict(&base_mission, "aborted", &json!({"reason": reason})),
        ("host_fault", 2)
    );
}

#[test]
fn mission_halt_fence_auto_resume_cooldown_and_budget_bounds() {
    // abort_halt_streak parsing remains exact.
    assert_eq!(super::abort_halt_streak("3 gate aborts in a row"), Some(3));
    assert_eq!(super::abort_halt_streak("4 gate aborts in a row"), Some(4));
    assert_eq!(super::abort_halt_streak("2 gate aborts in a row"), None);
    assert_eq!(
        super::abort_halt_streak("the scenarios fell from 7 to 6"),
        None
    );

    let halted_mission = |paused: bool, count: u32, last_ms: Option<i64>| -> Mission {
        serde_json::from_value(json!({
            "id": 1,
            "gate": "/g",
            "accept": "gate",
            "halted": "3 gate aborts in a row",
            "halt_at_ms": 1_000_000_i64,
            "paused": paused,
            "auto_resume_count": count,
            "last_auto_resume_ms": last_ms,
        }))
        .unwrap()
    };
    let cooldown = 600_000_i64;
    assert_eq!(
        super::auto_resume_halt_time(&halted_mission(false, 0, None), 1_600_000, 3, cooldown),
        Some(1_000_000)
    );
    assert_eq!(
        super::auto_resume_halt_time(
            &halted_mission(false, 2, Some(1_000_000)),
            1_600_000,
            3,
            cooldown
        ),
        Some(1_000_000)
    );
    assert_eq!(
        super::auto_resume_halt_time(
            &halted_mission(false, 1, Some(1_000_000)),
            1_599_999,
            3,
            cooldown
        ),
        None
    );
    assert_eq!(
        super::auto_resume_halt_time(
            &halted_mission(true, 0, Some(1_000_000)),
            2_000_000,
            3,
            cooldown
        ),
        None
    );
    assert_eq!(
        super::auto_resume_halt_time(
            &halted_mission(false, 3, Some(1_000_000)),
            2_000_000,
            3,
            cooldown
        ),
        None
    );
    // Saturating i64 extremes never overflow.
    assert_eq!(
        super::auto_resume_halt_time(
            &halted_mission(false, 0, Some(i64::MIN)),
            i64::MAX,
            3,
            cooldown
        ),
        Some(1_000_000)
    );
    assert_eq!(
        super::auto_resume_halt_time(
            &halted_mission(false, 0, Some(i64::MAX)),
            i64::MIN,
            3,
            cooldown
        ),
        None
    );
    assert_eq!(
        super::auto_resume_reason(&json!({"runnable_nodes": 1}), i64::MIN, i64::MAX, cooldown),
        Some(super::AutoResume::CooldownElapsed)
    );
    assert_eq!(
        super::auto_resume_reason(&json!({"runnable_nodes": 1}), i64::MAX, i64::MIN, cooldown),
        None
    );
}
