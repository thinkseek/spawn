use serde_json::json;

use super::{Flags, format_trace_table, parse_trace_task_id, trace, trace_cost};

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
