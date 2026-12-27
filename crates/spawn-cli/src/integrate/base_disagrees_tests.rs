use std::time::Duration;

use serde_json::json;

use super::{Mission, halt_reason, host_fault_backoff, host_fault_base, host_wait};

fn fields(
    scenario: &str,
    setup_s: Option<u64>,
    faults: u32,
    disagreements: u32,
) -> serde_json::Value {
    super::base_disagrees_fields(
        scenario,
        [1, 0],
        setup_s,
        faults,
        disagreements,
        host_fault_backoff(host_fault_base(None), faults),
        "the gate's log",
    )
}

#[test]
fn base_disagrees_record_escalation_backoff_hold_and_no_halt_contract() {
    let rec = fields("011.sh", Some(244), 1, 1);
    assert_eq!(
        (
            &rec["evidence"],
            &rec["scenario"],
            &rec["exits"],
            &rec["setup_s"],
            &rec["host_faults"],
            &rec["base_disagrees"],
            &rec["backoff_ms"],
            &rec["escalate"],
            &rec["alert"],
            &rec["log"]
        ),
        (
            &json!("base_disagrees"),
            &json!("011.sh"),
            &json!([1, 0]),
            &json!(244),
            &json!(1),
            &json!(1),
            &json!(300_000),
            &json!(false),
            &json!(false),
            &json!("the gate's log")
        )
    );
    assert!(rec.get("due_ms").is_none() && rec.get("candidate").is_none());
    assert_eq!(
        rec["reason"],
        "host fault: the base disagrees with itself: 011.sh exited 1, then 0 on the base, after a setup of 244 s; not a verdict, judged again later"
    );

    let no_setup = fields("011.sh", None, 1, 1);
    assert!(no_setup.get("setup_s").is_none() && no_setup.get("candidate").is_none());
    assert_eq!(
        no_setup["reason"],
        "host fault: the base disagrees with itself: 011.sh exited 1, then 0 on the base; not a verdict, judged again later"
    );

    // Never escalates; alerts only at the 3rd in a row; host_fault still escalates at the 2nd.
    let alerts: Vec<_> = (1..=6)
        .map(|n| {
            let r = fields("011.sh", None, n, n);
            (
                r["escalate"].as_bool().unwrap(),
                r["alert"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        alerts,
        [
            (false, false),
            (false, false),
            (false, true),
            (false, false),
            (false, false),
            (false, false)
        ]
    );
    let fault = super::host::host_fault(
        super::host::CHECK_TESTS_REGRESSION,
        "| == regression: check-tests.sh must still pass\n| FAILED api::tests::one: error connecting to server: Connection refused (os error 111)\n",
        Vec::new,
    )
    .unwrap();
    assert_eq!(
        (1..=4)
            .map(
                |n| super::host_fault_fields(&fault, n, Duration::from_secs(5), "")["escalate"]
                    .as_bool()
                    .unwrap()
            )
            .collect::<Vec<_>>(),
        [false, true, false, false]
    );

    // Shared exponential backoff capped at 1h.
    let base = host_fault_base(None);
    assert_eq!(
        (0..=7)
            .map(|n| host_fault_backoff(base, n).as_secs() / 60)
            .collect::<Vec<_>>(),
        [0, 5, 10, 20, 40, 60, 60, 60]
    );
    assert_eq!(
        host_fault_backoff(Duration::from_secs(4), 3),
        Duration::from_secs(16)
    );
    assert_eq!(host_fault_backoff(base, u32::MAX), Duration::from_hours(1));
}

#[test]
fn base_disagrees_host_wait_is_mission_wide_and_never_halts() {
    // Mission-wide hold until due_ms (another task in the same mission cannot bypass and
    // overwrite `due_ms`) and zero mission halts for any count.
    let due = 10_000_000;
    let waiting: Mission = serde_json::from_value(json!({"id": 1, "gate": "/g", "accept": "gate", "now_ms": due - 8_000, "gate_host_faults": 2, "gate_host_task": 4, "gate_host_due_ms": due, "gate_base_disagrees": 2})).unwrap();
    let other_task: super::Task = serde_json::from_value(
        json!({"id": 5, "agent_id": "agent_5", "session_id": "session_5", "state": "reported"}),
    )
    .unwrap();
    assert_eq!(
        (
            host_wait(&waiting, due - 8_000),
            host_wait(&waiting, due),
            super::gate_wait(&waiting, &other_task).map(|(w, _)| w)
        ),
        (
            Some(Duration::from_secs(8)),
            None,
            Some(super::Wait::HostFault)
        )
    );
    for count in [1, 2, 3, 10, 1000, u32::MAX] {
        let m: Mission = serde_json::from_value(json!({"id": 1, "gate": "/g", "accept": "gate", "gate_rejections": 2, "gate_aborts": 2, "gate_host_faults": count, "gate_base_disagrees": count})).unwrap();
        assert_eq!(halt_reason(&m, 7), None, "{count}");
    }
}
