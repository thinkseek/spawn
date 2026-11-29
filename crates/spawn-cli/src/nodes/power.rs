//! The low-battery soft drain over the store's node list (issue #91 P1a):
//! a node's `power` (as a P1 record or a spawn-node v1 heartbeat holds it:
//! `on_ac`, `battery_pct`, `charging`, `remaining_mins`; `null` or absent
//! for a node with no battery and no AC sensor, never a guess).
//!
//! A node on battery (`!on_ac`) at or under `SPAWN_NODE_LOW_BATTERY_PCT`
//! (default [`LOW_BATTERY_PCT`]; `0` turns it off) is `low_battery_drain`,
//! and so `effective_drained`, and [`schedulable`] (the eligibility a
//! scheduler reads) is false for it until it is plugged in or charged
//! above the threshold. It is read, never recorded: the owner's `drain`
//! and `undrain` are untouched, and a node plugged in again is eligible
//! at once.

use serde_json::{Value, json};

/// `SPAWN_NODE_LOW_BATTERY_PCT`'s default.
pub(crate) const LOW_BATTERY_PCT: u8 = 20;

/// `SPAWN_NODE_LOW_BATTERY_PCT`: the charge at or under which a node on
/// battery is soft-drained, `0` to `100` (`0` turns it off); anything else
/// keeps [`LOW_BATTERY_PCT`] and says why.
pub(crate) fn low_battery_pct(text: Option<&str>) -> (u8, Option<String>) {
    let Some(text) = text else {
        return (LOW_BATTERY_PCT, None);
    };
    match text.trim().parse::<u8>() {
        Ok(pct) if pct <= 100 => (pct, None),
        _ => (
            LOW_BATTERY_PCT,
            Some(format!(
                "SPAWN_NODE_LOW_BATTERY_PCT: {text:?} is not a whole percentage from 0 (off) \
                 to 100; using {LOW_BATTERY_PCT}"
            )),
        ),
    }
}

/// The threshold this process reads (`SPAWN_NODE_LOW_BATTERY_PCT`); a bad
/// value keeps the default and is said on stderr, once per process.
pub(crate) fn low_battery_from_env() -> u8 {
    static SAID: std::sync::Once = std::sync::Once::new();
    let (pct, warning) =
        low_battery_pct(crate::config::env_value("SPAWN_NODE_LOW_BATTERY_PCT").as_deref());
    if let Some(warning) = warning {
        SAID.call_once(|| eprintln!("{warning}"));
    }
    pct
}

/// Whether a node's `power` (as a record or a read holds it, `null` or
/// absent for none) puts it in the soft drain at `threshold`: on battery
/// and at or under it. `0` never does; no power, or no charge read, never
/// does.
pub(crate) fn low_battery(power: &Value, threshold: u8) -> bool {
    threshold > 0
        && power["on_ac"] == false
        && power["battery_pct"]
            .as_u64()
            .is_some_and(|pct| pct <= u64::from(threshold))
}

/// Whether work may be scheduled on `node` (one of the store's node list,
/// [`with_soft_drain`] or not): it answers (`live`, so neither lost nor
/// drained by the owner) and is not in the low-battery soft drain.
pub(crate) fn schedulable(node: &Value, threshold: u8) -> bool {
    node["state"] == "live" && !low_battery(&node["power"], threshold)
}

/// Each node of `nodes` (the store's list) with `low_battery_drain` (in
/// the soft drain at `threshold`), `effective_drained` (drained by the
/// owner, or soft-drained) and `schedulable` ([`schedulable`]); its
/// `state` and the owner's drain are left as they are.
pub(crate) fn with_soft_drain(nodes: &mut Value, threshold: u8) {
    for node in nodes.as_array_mut().into_iter().flatten() {
        let low = low_battery(&node["power"], threshold);
        let drained = node["state"] == "drained";
        let eligible = schedulable(node, threshold);
        if let Some(fields) = node.as_object_mut() {
            fields.insert("low_battery_drain".to_string(), json!(low));
            fields.insert("effective_drained".to_string(), json!(drained || low));
            fields.insert("schedulable".to_string(), json!(eligible));
        }
    }
}

#[cfg(test)]
mod tests;
