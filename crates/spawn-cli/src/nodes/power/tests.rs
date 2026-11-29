//! The low-battery soft drain, each without a machine: the threshold's
//! reading and the drain's rule over the store's node list.

use super::{LOW_BATTERY_PCT, low_battery, low_battery_pct, schedulable, with_soft_drain};
use serde_json::{Value, json};

#[test]
fn the_threshold_is_a_whole_percentage_and_zero_turns_it_off() {
    assert_eq!(low_battery_pct(None), (LOW_BATTERY_PCT, None));
    assert_eq!(LOW_BATTERY_PCT, 20);
    assert_eq!(low_battery_pct(Some("0")), (0, None));
    assert_eq!(low_battery_pct(Some(" 35 ")), (35, None));
    assert_eq!(low_battery_pct(Some("100")), (100, None));
    for bad in ["101", "-1", "x", "12.5", ""] {
        let (pct, warning) = low_battery_pct(Some(bad));
        assert_eq!(pct, LOW_BATTERY_PCT, "{bad}");
        assert!(
            warning
                .expect("said")
                .contains("SPAWN_NODE_LOW_BATTERY_PCT"),
            "{bad}"
        );
    }
}

#[test]
fn a_node_on_battery_at_or_under_the_threshold_is_soft_drained() {
    let on_battery = |pct: u64| {
        json!({"on_ac": false, "battery_pct": pct, "charging": false,
                                       "remaining_mins": null})
    };
    assert!(low_battery(&on_battery(20), 20));
    assert!(low_battery(&on_battery(3), 20));
    assert!(!low_battery(&on_battery(21), 20));
    assert!(!low_battery(&on_battery(5), 0), "0 turns it off");
    assert!(!low_battery(&Value::Null, 20), "no power, no drain");
    assert!(!low_battery(
        &json!({"on_ac": true, "battery_pct": 5, "charging": true, "remaining_mins": null}),
        20
    ));
    assert!(!low_battery(
        &json!({"on_ac": false, "battery_pct": null, "charging": false, "remaining_mins": null}),
        20
    ));
}

#[test]
fn the_soft_drain_marks_each_node_and_leaves_the_owners_drain_alone() {
    let mut nodes = json!([
        {"name": "mac24", "state": "live",
         "power": {"on_ac": false, "battery_pct": 15, "charging": false, "remaining_mins": 30}},
        {"name": "laptop", "state": "live",
         "power": {"on_ac": true, "battery_pct": 15, "charging": true, "remaining_mins": 60}},
        {"name": "desktop", "state": "live", "power": null},
        {"name": "held", "state": "drained", "power": null},
        {"name": "gone", "state": "lost",
         "power": {"on_ac": false, "battery_pct": 90, "charging": false, "remaining_mins": null}},
    ]);
    with_soft_drain(&mut nodes, 20);
    let read = |field: &str| -> Vec<Value> {
        nodes
            .as_array()
            .expect("a list")
            .iter()
            .map(|node| node[field].clone())
            .collect()
    };
    assert_eq!(
        read("low_battery_drain"),
        [true, false, false, false, false].map(Value::from)
    );
    assert_eq!(
        read("effective_drained"),
        [true, false, false, true, false].map(Value::from)
    );
    assert_eq!(
        read("schedulable"),
        [false, true, true, false, false].map(Value::from)
    );
    assert_eq!(
        read("state"),
        ["live", "live", "live", "drained", "lost"].map(Value::from),
        "the state is the store's, untouched"
    );
    // Off: nobody is soft-drained.
    let mut off = nodes.clone();
    with_soft_drain(&mut off, 0);
    assert_eq!(off[0]["low_battery_drain"], false);
    assert_eq!(off[0]["effective_drained"], false);
    assert!(schedulable(&off[0], 0));
}
