use std::time::Duration;

use serde_json::{Value, json};

use super::{CANNOT_JUDGE, cannot_judge_fields, halt_reason, host_fault_backoff, host_fault_base};

#[test]
fn cannot_judge_record_cause_extraction_and_no_halt_contract() {
    let fields = |n| {
        cannot_judge_fields(
            "029.sh",
            n,
            host_fault_backoff(host_fault_base(None), n),
            "the gate's log",
        )
    };
    let rec = fields(1);
    assert_eq!(
        (
            &rec["evidence"],
            &rec["scenario"],
            &rec["host_faults"],
            &rec["backoff_ms"],
            &rec["escalate"],
            &rec["log"],
            &rec["cause"]
        ),
        (
            &json!(CANNOT_JUDGE),
            &json!("029.sh"),
            &json!(1),
            &json!(300_000),
            &json!(false),
            &json!("the gate's log"),
            &Value::Null
        )
    );
    assert!(
        rec["evidence"] == "cannot_judge"
            && rec.get("due_ms").is_none()
            && rec.get("candidate").is_none()
    );
    assert_eq!(
        rec["reason"],
        "host fault: this host cannot judge 029.sh (the gate's log gives no cause); not a verdict on the work, judged again in 5 min"
    );
    let second = fields(2);
    assert_eq!(
        (&second["escalate"], &second["backoff_ms"]),
        (&json!(true), &json!(600_000))
    );

    let line_073 = "073: cannot judge: SPAWN_TEST_DATABASE_URL names no PostgreSQL server, and the race needs two connections (the gate starts one from SPAWN_GATE_PG_BIN or SPAWN_GATE_PG_IMAGE)";
    let log = format!(
        "| server: none\n| == candidate: 044.sh must pass\n| 044: ok\n| == candidate: 073.sh must pass\n| 073: starting\n| {line_073}\n| == candidate: 075.sh must pass\n| 075: cannot judge: something else entirely\n"
    );
    let r73 = cannot_judge_fields("073.sh", 1, Duration::from_mins(5), &log);
    let reason = r73["reason"].as_str().unwrap();
    assert_eq!(r73["cause"], line_073);
    assert!(
        reason.contains(&format!("it says: {line_073}"))
            && !reason.contains("systemd")
            && !reason.contains("something else")
    );

    let r29 = cannot_judge_fields(
        "029.sh",
        1,
        Duration::from_mins(5),
        "| == candidate: 029.sh must pass\n! 029: cannot be judged here: no systemd user manager is reachable\n",
    );
    assert_eq!(
        r29["cause"],
        "029: cannot be judged here: no systemd user manager is reachable"
    );
    assert_eq!(
        super::cannot_judge_cause(
            "073.sh",
            "| == base: 073.sh\n| 073: cannot judge: first\n| 073: cannot judge: last\n"
        )
        .as_deref(),
        Some("073: cannot judge: last")
    );

    let stage = cannot_judge_fields(
        "073.sh",
        1,
        Duration::from_mins(5),
        "| == base: 073.sh\n| stage gate cannot judge 120ms base: 073.sh\n| == candidate: 073.sh must pass\n",
    );
    assert!(
        stage["cause"] == Value::Null
            && stage["reason"]
                .as_str()
                .unwrap()
                .contains("the gate's log gives no cause")
    );
    assert_eq!(
        super::cannot_judge_cause(
            "073.sh",
            "| == base: 029.sh\n| 029: cannot be judged here: x\n"
        ),
        None
    );

    for count in [1, 2, 3, 10, 1000, u32::MAX] {
        let m: super::Mission = serde_json::from_value(json!({"id": 1, "gate": "/g", "accept": "gate", "gate_rejections": 2, "gate_aborts": 2, "gate_host_faults": count})).unwrap();
        assert_eq!(halt_reason(&m, 7), None, "{count}");
    }
}
