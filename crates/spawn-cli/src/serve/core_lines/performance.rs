//! The performance line and its report-to-live record.

use serde_json::{Value, json};

use super::{DAY_MS, Figure, Line};

const PERFORMANCE_KEPT_MS: i64 = 60_000;
const BY_MISSION: &str = "report_to_live_by_mission";
const RTL_WINDOW: &str = "report_to_live_window";
const COVERED_WINDOW: &str = "7d";
const SINCE_THE_RECORD: &str = "since the deploy record began";
const REPORT_TO_LIVE_WINDOW_MS: i64 = 7 * DAY_MS;

type Kept = Option<(i64, Value, Value)>;
static PERFORMANCE: std::sync::Mutex<Kept> = std::sync::Mutex::new(None);

pub(super) fn performance(scorecard: &Value, cost: &Value) -> Value {
    let fleet_scope = scorecard["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|scope| scope["scope"] == "fleet");
    let fleet = fleet_scope.map_or(Value::Null, |scope| scope["dimensions"].clone());
    let drill_pass_rate = fleet_scope
        .and_then(|s| s.pointer("/trust/pillars/verification/value"))
        .cloned()
        .unwrap_or(Value::Null);
    let gate = &fleet["gate_time"];
    let decided_nothing = match (gate["undecided_ms"].as_f64(), gate["total_ms"].as_f64()) {
        (Some(undecided), Some(total)) if total > 0.0 => json!(undecided / total),
        _ => Value::Null,
    };
    let live = &fleet["report_to_live"];
    let mut values = json!({
        "report_to_live": live["value"],
        "gate_time": gate["value"],
        "decided_nothing": decided_nothing,
        "first_pass": fleet["first_pass"]["value"],
        "usd_per_landing": cost["usd_per_landing"],
        "drill_pass_rate": drill_pass_rate,
    });
    let by_mission = by_mission(scorecard);
    if !by_mission.is_empty() {
        values[BY_MISSION] = Value::Array(by_mission);
    }
    if live["covered"] == true {
        values[RTL_WINDOW] = json!(COVERED_WINDOW);
    } else if live["covered"] == false {
        values["measuring_since_ms"] = live["measured_from_ms"].clone();
        if !live["value"].is_null() && !live["measured_from_ms"].is_null() {
            values[RTL_WINDOW] = json!(SINCE_THE_RECORD);
        }
    }
    values
}

fn by_mission(scorecard: &Value) -> Vec<Value> {
    let mut missions: Vec<(i64, Value)> = scorecard["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|scope| scope["scope"] == "mission")
        .filter_map(|scope| {
            let mission = scope["mission"].as_i64()?;
            let live = &scope["dimensions"]["report_to_live"];
            let n = live["n"].as_u64().filter(|n| *n > 0)?;
            Some((
                mission,
                json!({
                    "mission": mission,
                    "value": live["value"],
                    "n": n,
                    "live_at_landing": live["live_at_landing"].as_u64().unwrap_or(0),
                }),
            ))
        })
        .collect();
    missions.sort_by_key(|(mission, _)| *mission);
    missions.into_iter().map(|(_, figure)| figure).collect()
}

pub(super) fn measured(mut values: Value, first_deploy_ms: Option<i64>, now_ms: i64) -> Value {
    let Some(first) = first_deploy_ms else {
        values["report_to_live"] = Value::Null;
        values["measuring_since_ms"] = Value::Null;
        values[RTL_WINDOW] = Value::Null;
        return values;
    };
    if first <= now_ms.saturating_sub(REPORT_TO_LIVE_WINDOW_MS) {
        if let Some(obj) = values.as_object_mut() {
            obj.remove("measuring_since_ms");
        }
        values[RTL_WINDOW] = json!(COVERED_WINDOW);
    } else {
        values["measuring_since_ms"] = json!(first);
        values[RTL_WINDOW] = if values["report_to_live"].is_null() {
            Value::Null
        } else {
            json!(SINCE_THE_RECORD)
        };
    }
    values
}

pub(super) fn measured_samples(mut samples: Value, first_deploy_ms: Option<i64>) -> Value {
    let covered_from = first_deploy_ms.map(|first| first.saturating_add(REPORT_TO_LIVE_WINDOW_MS));
    for sample in samples.as_array_mut().into_iter().flatten() {
        let kept = matches!((sample["at_ms"].as_i64(), covered_from), (Some(at), Some(from)) if at >= from);
        if !kept && let Some(values) = sample["values"].as_object_mut() {
            values.remove("performance.report_to_live");
        }
    }
    samples
}

pub(super) fn performance_now(
    store: &spawn_postgres::PostgresStore,
    now_ms: i64,
    parts: &mut super::Parts,
) -> (Value, Value) {
    let (mut kept, held) = kept_now(now_ms, parts);
    if let Some(held) = held {
        return held;
    }
    parts.performance = Some("measured");
    let root = crate::env_value("SPAWN_WORKSPACE_ROOT");
    let scorecard = super::timed(&mut parts.archive, || {
        crate::scorecard::measure_api(
            store,
            root.as_deref().map(std::path::Path::new),
            &crate::scorecard::Query::default(),
        )
    })
    .unwrap_or(Value::Null);
    let cost = super::timed(&mut parts.cost, || {
        crate::cost::window_of(Some("7d"))
            .and_then(|(name, length_ms)| crate::cost::summary(store, name, length_ms))
    })
    .unwrap_or(Value::Null);
    let (first_deploy_ms, database_now_ms) = super::timed(&mut parts.archive, || {
        (
            store.first_deploy_finished_ms().ok().flatten(),
            store.database_now_ms().unwrap_or(now_ms),
        )
    });
    let values = measured(
        performance(&scorecard, &cost),
        first_deploy_ms,
        database_now_ms,
    );
    let cost_total = cost["total"].clone();
    *kept = Some((now_ms, values.clone(), cost_total.clone()));
    (values, cost_total)
}

fn kept_now(
    now_ms: i64,
    parts: &mut super::Parts,
) -> (std::sync::MutexGuard<'static, Kept>, Option<(Value, Value)>) {
    let kept = super::timed(&mut parts.lock_wait, || {
        PERFORMANCE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    let held = kept
        .as_ref()
        .filter(|(at, _, _)| (0..PERFORMANCE_KEPT_MS).contains(&now_ms.saturating_sub(*at)))
        .map(|(_, values, cost_total)| (values.clone(), cost_total.clone()));
    if held.is_some() {
        parts.performance = Some("kept");
    }
    (kept, held)
}

pub(super) fn performance_line(performance: &Value) -> Line {
    let mut report_to_live = Figure::new(
        "performance.report_to_live",
        "Time from report to live",
        "ms",
        performance["report_to_live"].clone(),
    );
    report_to_live.measuring_since_ms = performance["measuring_since_ms"].clone();
    report_to_live.window = match performance[RTL_WINDOW].as_str() {
        Some(COVERED_WINDOW) => Some(COVERED_WINDOW),
        Some(SINCE_THE_RECORD) => Some(SINCE_THE_RECORD),
        _ => None,
    };
    report_to_live.by_mission = performance.get(BY_MISSION).cloned();
    Line {
        name: "performance",
        north_star: report_to_live,
        guardrails: vec![
            Figure::new(
                "performance.gate_time",
                "Gate time per run",
                "ms",
                performance["gate_time"].clone(),
            ),
            Figure::new(
                "performance.decided_nothing",
                "Gate time that decided nothing",
                "share",
                performance["decided_nothing"].clone(),
            ),
            Figure::new(
                "performance.first_pass",
                "Landings that pass first time",
                "share",
                performance["first_pass"].clone(),
            ),
            Figure::new(
                "performance.usd_per_landing",
                "Dollars per landing (priced use only)",
                "usd",
                performance["usd_per_landing"].clone(),
            ),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::{measured, performance_line};
    use serde_json::json;

    #[test]
    fn performance_report_to_live_window_and_coverage_matrix() {
        let now = 1_800_000_000_000_i64;
        let vals = measured(
            json!({"report_to_live": 3_600_000}),
            Some(now - 2 * 86_400_000),
            now,
        );
        let l = performance_line(&vals);
        assert_eq!(l.name, "performance");
        assert_eq!(l.north_star.value, json!(3_600_000));

        let covered = measured(
            json!({"report_to_live": 1_800_000}),
            Some(now - 10 * 86_400_000),
            now,
        );
        let lc = performance_line(&covered);
        assert_eq!(lc.north_star.window, Some("7d"));
    }
}
