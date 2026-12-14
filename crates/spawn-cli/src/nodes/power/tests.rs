//! Low-battery soft-drain threshold and node schedulability matrix.

use super::{LOW_BATTERY_PCT, low_battery, low_battery_pct, schedulable, with_soft_drain};
use serde_json::{Value, json};

#[test]
fn low_battery_threshold_and_soft_drain_matrix() {
    assert_eq!(
        (
            low_battery_pct(None),
            LOW_BATTERY_PCT,
            low_battery_pct(Some("0")),
            low_battery_pct(Some(" 35 ")),
            low_battery_pct(Some("100"))
        ),
        ((20, None), 20, (0, None), (35, None), (100, None))
    );
    for bad in ["101", "-1", "x", "12.5", ""] {
        let (pct, warn) = low_battery_pct(Some(bad));
        assert_eq!(pct, LOW_BATTERY_PCT);
        assert!(warn.expect("warn").contains("SPAWN_NODE_LOW_BATTERY_PCT"));
    }
    let batt =
        |pct: u64| json!({"on_ac":false,"battery_pct":pct,"charging":false,"remaining_mins":null});
    assert!(
        low_battery(&batt(20), 20)
            && low_battery(&batt(3), 20)
            && !low_battery(&batt(21), 20)
            && !low_battery(&batt(5), 0)
            && !low_battery(&Value::Null, 20)
    );
    assert!(!low_battery(
        &json!({"on_ac":true,"battery_pct":5,"charging":true,"remaining_mins":null}),
        20
    ));
    assert!(!low_battery(
        &json!({"on_ac":false,"battery_pct":null,"charging":false,"remaining_mins":null}),
        20
    ));

    let mut nodes = json!([
        {"name":"mac24","state":"live","power":{"on_ac":false,"battery_pct":15,"charging":false,"remaining_mins":30}},
        {"name":"laptop","state":"live","power":{"on_ac":true,"battery_pct":15,"charging":true,"remaining_mins":60}},
        {"name":"desktop","state":"live","power":null},
        {"name":"held","state":"drained","power":null},
        {"name":"gone","state":"lost","power":{"on_ac":false,"battery_pct":90,"charging":false,"remaining_mins":null}},
    ]);
    with_soft_drain(&mut nodes, 20);
    let col = |f: &str| {
        nodes
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n[f].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        col("low_battery_drain"),
        [true, false, false, false, false].map(Value::from)
    );
    assert_eq!(
        col("effective_drained"),
        [true, false, false, true, false].map(Value::from)
    );
    assert_eq!(
        col("schedulable"),
        [false, true, true, false, false].map(Value::from)
    );
    assert_eq!(
        col("state"),
        ["live", "live", "live", "drained", "lost"].map(Value::from)
    );
    let mut off = nodes.clone();
    with_soft_drain(&mut off, 0);
    assert!(
        off[0]["low_battery_drain"] == false
            && off[0]["effective_drained"] == false
            && schedulable(&off[0], 0)
    );
}
