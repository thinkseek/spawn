//! Low-battery soft drain over node lists (`SPAWN_NODE_LOW_BATTERY_PCT`).

use serde_json::{Value, json};

pub(crate) const LOW_BATTERY_PCT: u8 = 20;

pub(crate) fn low_battery_pct(text: Option<&str>) -> (u8, Option<String>) {
    let Some(text) = text else {
        return (LOW_BATTERY_PCT, None);
    };
    match text.trim().parse::<u8>() {
        Ok(pct) if pct <= 100 => (pct, None),
        _ => (
            LOW_BATTERY_PCT,
            Some(format!(
                "SPAWN_NODE_LOW_BATTERY_PCT: {text:?} is not a whole percentage from 0 (off) to 100; using {LOW_BATTERY_PCT}"
            )),
        ),
    }
}

pub(crate) fn low_battery_from_env() -> u8 {
    static SAID: std::sync::Once = std::sync::Once::new();
    let (pct, warning) =
        low_battery_pct(crate::config::env_value("SPAWN_NODE_LOW_BATTERY_PCT").as_deref());
    if let Some(w) = warning {
        SAID.call_once(|| eprintln!("{w}"));
    }
    pct
}

pub(crate) fn low_battery(power: &Value, threshold: u8) -> bool {
    threshold > 0
        && power["on_ac"] == false
        && power["battery_pct"]
            .as_u64()
            .is_some_and(|pct| pct <= u64::from(threshold))
}

pub(crate) fn schedulable(node: &Value, threshold: u8) -> bool {
    node["state"] == "live" && !low_battery(&node["power"], threshold)
}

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
