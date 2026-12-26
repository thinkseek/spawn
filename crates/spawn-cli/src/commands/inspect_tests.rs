use serde_json::json;

use super::{
    Flags, build_failure_summary, format_failure_summary, format_trace_table, parse_trace_task_id,
    trace, trace_cost,
};

fn failure_event(
    task_id: i64,
    event_id: i64,
    kind: &str,
    verdict: Option<&str>,
    reason: Option<&str>,
    by: Option<&str>,
) -> serde_json::Value {
    json!({
        "task_id": task_id,
        "mission_task_id": task_id,
        "mission_id": 3,
        "state": "cancelled",
        "updated_at_ms": 2_000,
        "event": {
            "id": event_id,
            "at_ms": 2_000,
            "type": kind,
            "verdict": verdict,
            "class": null,
            "reason": reason,
            "by": by,
            "yielded": false,
            "reissued_as": null,
            "reassigned_as": null,
        }
    })
}

#[test]
fn failure_summary_buckets_and_missing_counts_are_explicit() {
    let mut events = vec![
        failure_event(
            1,
            10,
            "task.gated",
            Some("rejected"),
            Some("check failed"),
            None,
        ),
        failure_event(2, 11, "task.gated", Some("host_fault"), None, None),
        failure_event(
            3,
            12,
            "task.gated",
            Some("aborted"),
            Some("command timed out"),
            None,
        ),
        failure_event(
            4,
            13,
            "task.gated",
            Some("stale"),
            Some("behind main"),
            None,
        ),
        failure_event(5, 14, "task.cancelled", None, None, Some("operator")),
        failure_event(6, 15, "task.aborted", None, None, None),
    ];
    let mut orphan = failure_event(8, 16, "task.gated", Some("host_fault"), None, None);
    orphan["mission_task_id"] = json!(null);
    events.push(orphan);
    let mut missing_id = failure_event(0, 17, "task.aborted", None, None, None);
    missing_id["task_id"] = json!(null);
    events.push(missing_id);
    let cancelled = json!({
        "task_id": 7,
        "mission_task_id": 7,
        "mission_id": 3,
        "state": "cancelled",
        "updated_at_ms": 2_000,
        "event": null,
    });
    let evidence = json!({"events": events, "cancelled_tasks": [cancelled]});
    let report = build_failure_summary(&evidence, 1_000, 3_000);
    assert_eq!(report["totals"]["tasks"], 8);
    assert_eq!(report["totals"]["matching_events"], 8);
    assert_eq!(report["buckets"]["gate_rejected"], 1);
    assert_eq!(report["buckets"]["host_fault"], 2);
    assert_eq!(report["buckets"]["timeout"], 1);
    assert_eq!(report["buckets"]["superseded"], 1);
    assert_eq!(report["buckets"]["manual_cancel"], 1);
    assert_eq!(report["buckets"]["unknown"], 2);
    assert_eq!(report["missing"]["events_without_task_id"], 1);
    assert_eq!(report["missing"]["events_without_mission_task"], 1);
    assert_eq!(report["missing"]["cancelled_tasks_without_event"], 1);
    assert_eq!(report["missing"]["tasks_without_cause_detail"], 2);
    assert_eq!(report["missing"]["unclassified_tasks"], 2);
    let table = format_failure_summary(&report);
    assert!(table.contains("SPAWN TRACE SUMMARY"));
    assert!(table.contains("gate_rejected"));
    assert!(table.contains("cancelled_tasks_without_event=1"));
    assert!(table.contains("T7"));
}

#[test]
fn failure_summary_uses_latest_event_per_task_not_input_order() {
    let stale = failure_event(1, 20, "task.gated", Some("stale"), None, None);
    let rejected = failure_event(1, 19, "task.gated", Some("rejected"), None, None);
    let evidence = json!({"events": [stale, rejected], "cancelled_tasks": []});
    let report = build_failure_summary(&evidence, 0, 100);
    assert_eq!(report["totals"]["tasks"], 1);
    assert_eq!(report["buckets"]["superseded"], 1);
    assert_eq!(report["buckets"]["gate_rejected"], 0);
    assert_eq!(report["tasks"][0]["event_id"], 20);
}

#[test]
fn trace_summary_validates_flag_combinations_before_opening_store() {
    let bad_since = Flags::parse_with_switches(
        &["--summary".into(), "--since".into(), "soon".into()],
        &["json", "summary"],
    )
    .expect("flag syntax");
    assert!(
        trace(&bad_since)
            .expect_err("bad span")
            .contains("positive span")
    );

    let zero_since = Flags::parse_with_switches(
        &["--summary".into(), "--since".into(), "0s".into()],
        &["json", "summary"],
    )
    .expect("flag syntax");
    assert!(trace(&zero_since).is_err());

    let both = Flags::parse_with_switches(
        &["--summary".into(), "--task".into(), "4".into()],
        &["json", "summary"],
    )
    .expect("flag syntax");
    assert!(
        trace(&both)
            .expect_err("mutually exclusive")
            .contains("mutually exclusive")
    );

    let since_with_task = Flags::parse_with_switches(
        &["--task".into(), "4".into(), "--since".into(), "1h".into()],
        &["json", "summary"],
    )
    .expect("flag syntax");
    assert!(
        trace(&since_with_task)
            .expect_err("since requires summary")
            .contains("requires --summary")
    );
}

#[test]
fn trace_rejects_unknown_flag_before_opening_store() {
    let flags = Flags::parse_with_switches(&["--bogus".into(), "1".into()], &["json"])
        .expect("valid flag syntax");
    let err = trace(&flags).expect_err("unknown flag must fail");
    assert!(
        err.contains("--bogus") && err.contains("spawn trace --task <id>"),
        "{err}"
    );
}

#[test]
fn trace_parses_valid_task_flag_and_rejects_non_positive_or_extra_flags() {
    let ok =
        Flags::parse_with_switches(&["--task".into(), "42".into(), "--json".into()], &["json"])
            .expect("valid flags");
    assert_eq!(parse_trace_task_id(&ok), Ok(42));
    assert!(ok.switch("json"));

    for bad in ["0", "-5", "abc"] {
        let flags =
            Flags::parse_with_switches(&["--task".into(), bad.into()], &["json"]).expect("syntax");
        let err = trace(&flags).expect_err("non-positive task must fail");
        assert!(err.contains("positive integer"), "{bad}: {err}");
    }

    let extra = Flags::parse_with_switches(
        &["--task".into(), "7".into(), "--extra".into(), "1".into()],
        &["json"],
    )
    .expect("syntax");
    let err = trace(&extra).expect_err("extra flag must fail");
    assert!(err.contains("--extra"), "{err}");
}

#[test]
fn trace_table_never_prints_zero_usd_for_unpriced_tokens() {
    let report = json!({
        "schema_version": 1,
        "task": {"id": 12, "mission_id": 3, "state": "delivered",
                 "preset_id": "p-a", "model_label": "model-a", "revisions": 1,
                 "quality_rejections": 1, "gated": true, "created_at_ms": 1_000},
        "time": {"model_ms": 3_000, "gate_ms": 4_000, "queue_ms": 2_000},
        "cost": {"usd": null, "messages": 2, "priced_messages": 0,
                 "unpriced_messages": 2, "unpriced_tokens": 123,
                 "tokens": {"input": 100, "output": 23}},
        "missing": {"jobs_without_lease": 1, "terminal_jobs_without_finish": 2,
                    "jobs_without_usage": 3, "cost_rows_linked_by_execution": 4,
                    "recovery_events_unparsed": 5},
        "sessions": [{"session_id": "session-a", "executions": ["exec_agent-00000001"],
                      "first_at_ms": 2_000, "observations": 7}],
        "jobs": [{"job_id": "agent-00000001", "kind": "agent", "state": "dead_letter",
                  "model": "model-a", "node_id": "n1", "queue_ms": 1_000, "run_ms": 3_000}],
        "recovery": [{"kind": "retry_scheduled", "recorded_at_ms": 5_000,
                      "next_retry_at_ms": 9_000, "fault": {"kind": "rate_limited"},
                      "record": {"attempt": 1, "job_id": "agent-00000001"}}],
        "stages": [{"stage": "gated", "verdict": "fail", "at_ms": 6_000},
                   {"stage": "reviewed", "verdict": "rejected", "at_ms": 7_000}]
    });
    let table = format_trace_table(&report);
    assert!(table.contains("unpriced (123 tokens)"), "{table}");
    assert!(
        !table.contains("$0.00") && !table.contains("{:<"),
        "{table}"
    );
    for want in [
        "SESSION",
        "OFFSET",
        "model 3.0s",
        "gate 4.0s",
        "queue 2.0s",
        "session-a",
        "agent-00000001",
        "retry #1",
        "gated",
        "rejected",
        "jobs_without_lease=1",
        "recovery_events_unparsed=5",
    ] {
        assert!(table.contains(want), "{want} in {table}");
    }
}

#[test]
fn trace_table_distinguishes_known_usd_from_unpriced_rows() {
    let cost = json!({"usd": 0.25, "unpriced_tokens": 90});
    assert_eq!(trace_cost(&cost), "$0.2500 known + 90 unpriced tokens");
    assert_eq!(
        trace_cost(&json!({"usd": null, "unpriced_tokens": 0, "messages": 0})),
        "no usage"
    );
}
