//! The performance line and its report-to-live record.

use serde_json::{Value, json};

use super::{DAY_MS, Figure, Line};

/// How long the performance figures are kept: a Home poll must not compute
/// the 7-day scorecard and cost window again at every request.
const PERFORMANCE_KEPT_MS: i64 = 60_000;

/// The performance figures of the last read and the 7-day cost window's
/// `total` (objective 088), and when.
static PERFORMANCE: std::sync::Mutex<Kept> = std::sync::Mutex::new(None);

/// The performance line's values (objective 086), from the Scorecard's
/// answer over its default 7 days and `/api/cost?window=7d`'s: the fleet
/// scope's `report_to_live` value, `gate_time` value (the median),
/// `gate_time`'s `undecided_ms` over its `total_ms` (null when the total is
/// 0), `first_pass` value, and the cost window's `usd_per_landing`. A value
/// the page does not have is null. Report to live is the Scorecard's value
/// over what the live record covers (objective 132; objective 095 leaves
/// out the landings from before the record began). While the 7 days are
/// not covered (`report_to_live`'s `covered` false), `measuring_since_ms` is
/// its `measured_from_ms` (the record's start) and, with a value, its
/// window ([`RTL_WINDOW`]) is [`SINCE_THE_RECORD`]; covered, it is
/// [`COVERED_WINDOW`]. [`measured`] says the same from the record's start
/// alone. With a mission's live landing, [`BY_MISSION`] says each mission's
/// report to live ([`by_mission`]).
pub(super) fn performance(scorecard: &Value, cost: &Value) -> Value {
    let fleet = scorecard["scopes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|scope| scope["scope"] == "fleet")
        .map_or(Value::Null, |scope| scope["dimensions"].clone());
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

/// The performance values' key for each mission's report to live
/// (objective 159).
const BY_MISSION: &str = "report_to_live_by_mission";

/// Each mission's report to live beside the fleet's (objective 159): every
/// mission scope with a live landing (`report_to_live.n` above 0) as
/// `{mission, value, n, live_at_landing}`, by mission; `value` is null below
/// the Scorecard's minimum. The fleet's figure mixes the missions a deploy
/// ships with those live when they land, so each is said on its own.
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

/// The performance values' key for the window report to live is read over.
const RTL_WINDOW: &str = "report_to_live_window";

/// Report to live's window once the live record covers the 7 days.
const COVERED_WINDOW: &str = "7d";

/// Report to live's window while the live record does not cover the 7 days
/// (objective 132): it is over what the record covers.
const SINCE_THE_RECORD: &str = "since the deploy record began";

/// The window report to live is measured over: the Scorecard's default.
const REPORT_TO_LIVE_WINDOW_MS: i64 = 7 * DAY_MS;

/// `values` with report to live said over what the live record covers
/// (objective 132), from the record's start `first_deploy_ms` (the first
/// `deploy.finished`; `None` without one or when it cannot be read). Later
/// than `now_ms` less the window: `measuring_since_ms` is the record's start
/// and, with a value, the window is [`SINCE_THE_RECORD`]. Without a record:
/// no value, no start and no window. Covered: the value with the window
/// [`COVERED_WINDOW`] and no start.
pub(super) fn measured(mut values: Value, first_deploy_ms: Option<i64>, now_ms: i64) -> Value {
    let Some(first) = first_deploy_ms else {
        values["report_to_live"] = Value::Null;
        values["measuring_since_ms"] = Value::Null;
        values[RTL_WINDOW] = Value::Null;
        return values;
    };
    if first <= now_ms.saturating_sub(REPORT_TO_LIVE_WINDOW_MS) {
        if let Some(values) = values.as_object_mut() {
            values.remove("measuring_since_ms");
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

/// `samples` (`host.core_lines`, `[{at_ms, values}]`) without a report to
/// live taken before the live record covered its window, for two reasons:
/// the samples from before objective 095 hold the record's start, not the
/// wait (106 h, sampled live at 19:24, rev-e F1 on 7b1dd20a), and all of
/// them fall before then; the samples since (objective 132) are sound but
/// over fewer than the trend's 7 days. So a sample before `first_deploy_ms`
/// plus the window is never drawn. Without a record (`None`), none is kept.
/// The other figures stay as they are.
pub(super) fn measured_samples(mut samples: Value, first_deploy_ms: Option<i64>) -> Value {
    let covered_from = first_deploy_ms.map(|first| first.saturating_add(REPORT_TO_LIVE_WINDOW_MS));
    for sample in samples.as_array_mut().into_iter().flatten() {
        let at = sample["at_ms"].as_i64();
        let kept = matches!((at, covered_from), (Some(at), Some(from)) if at >= from);
        if !kept && let Some(values) = sample["values"].as_object_mut() {
            values.remove("performance.report_to_live");
        }
    }
    samples
}

/// The performance values and the 7-day cost window's `total`, kept for
/// [`PERFORMANCE_KEPT_MS`]: computed from the 7-day scorecard and cost
/// window as the pages compute them, report to live said over what the
/// live record covers ([`measured`]). A part that cannot be read
/// counts as not collected. The Scorecard's and the cost window's times go
/// in `parts` when they are computed, not when they are kept.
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
        crate::scorecard::measure(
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

/// The kept performance figures: when, the values and the cost total.
type Kept = Option<(i64, Value, Value)>;

/// The kept performance figures' lock, the wait for it timed as
/// `lock_wait` (behind another reader computing them, cc-astra A35), and
/// the figures kept within [`PERFORMANCE_KEPT_MS`] of `now_ms`, if any
/// (then marked `kept`).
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

/// The performance line ([`performance`]'s values).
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
                // The Cost page's priced dollars only: usage on a model no
                // price names is not in it (cc-astra A11).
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
