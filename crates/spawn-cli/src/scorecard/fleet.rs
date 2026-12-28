//! `/api/scorecard/fleet?window=24h|7d|30d|90d[&until=<RFC 3339>]`.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use spawn_postgres::PostgresStore;

use super::interventions::{KINDS, milli, per_agent_hour};
use super::measure::{Window, union_ms};
use super::time::{DAY_MS, HOUR_MS};
use super::{Failure, named_window};

pub(crate) const WINDOWS: [(&str, i64); 4] = [
    ("24h", DAY_MS),
    ("7d", 7 * DAY_MS),
    ("30d", 30 * DAY_MS),
    ("90d", 90 * DAY_MS),
];
const TIERS: [&str; 6] = [
    "rules",
    "model",
    "dispatcher",
    "supervisor",
    "human",
    "liveness",
];
const OUTCOMES: [&str; 5] = ["landed", "accepted", "cancelled", "aborted", "over_budget"];

pub(crate) fn window_of(
    window: Option<&str>,
    until: Option<&str>,
    now: impl FnOnce() -> Result<i64, Failure>,
) -> Result<(&'static str, Window), Failure> {
    named_window(&WINDOWS, window, until, now)
}

fn count(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn count_map(src: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .map(|k| ((*k).to_string(), json!(count(&src[k]))))
        .collect()
}

pub(crate) fn measure(store: &PostgresStore, name: &str, window: Window) -> Result<Value, Failure> {
    let counts = store
        .experience_window(window.since, window.until)
        .map_err(|e| Failure::Record(e.to_string()))?;
    Ok(answer(&counts, name, window))
}

pub(crate) fn answer(counts: &Value, name: &str, window: Window) -> Value {
    let ladder = count_map(&counts["ladder"], &TIERS);
    let extra: BTreeMap<_, _> = counts["ladder"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(t, _)| !TIERS.contains(&t.as_str()))
        .map(|(t, n)| (t, count(n)))
        .collect();
    let ladder_extra: Vec<Value> = extra.into_iter().map(|(t, n)| json!([t, n])).collect();
    let agent_ms = count(&counts["agent_ms"]);
    let by_kind = count_map(&counts["interventions"], &KINDS);
    let interventions: i64 = counts["interventions"].as_object().map_or(0, |m| {
        m.values().fold(0_i64, |a, v| a.saturating_add(count(v)))
    });
    let outcomes = count_map(&counts["outcomes"], &OUTCOMES);
    let landings = count(&outcomes["landed"]).saturating_add(count(&outcomes["accepted"]));
    let j = &counts["judgements"];
    let missions: Vec<Value> = counts["missions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| idle(m, window))
        .collect();
    json!({
        "window": name,
        "since_ms": window.since,
        "until_ms": window.until,
        "ladder": ladder,
        "ladder_extra": ladder_extra,
        "agent_hours": milli(agent_ms, HOUR_MS),
        "human_per_agent_hour": per_agent_hour(count(&ladder["human"]), agent_ms),
        "escalations": count(&counts["escalations"]),
        "interventions": { "total": interventions, "by_kind": by_kind },
        "outcomes": outcomes,
        "landed_per_day": milli(landings.saturating_mul(DAY_MS), window.until.saturating_sub(window.since)),
        "judgements": {
            "total": count(&j["total"]),
            "by_judge": j["by_judge"].as_object().cloned().unwrap_or_default(),
            "judge_unavailable": count(&j["judge_unavailable"]),
            "disagreements": count(&j["disagreements"]),
            "model_latency_p50_ms": j["model_latency_p50_ms"].as_f64().map_or(Value::Null, |m| json!(m.round())),
        },
        "missions": missions,
    })
}

fn intervals(value: &Value) -> Vec<(i64, Option<i64>)> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p[0].as_i64()?, p[1].as_i64())))
        .collect()
}

fn idle(mission: &Value, window: Window) -> Value {
    let span = Window {
        since: count(&mission["opened_at_ms"]).max(window.since),
        until: mission["closed_at_ms"]
            .as_i64()
            .map_or(window.until, |c| c.min(window.until)),
    };
    let span_ms = span.until.saturating_sub(span.since).max(0);
    let (tasks, pauses) = (intervals(&mission["tasks"]), intervals(&mission["pauses"]));
    let (busy_ms, paused_ms) = if span_ms > 0 {
        let both: Vec<_> = tasks.iter().chain(&pauses).copied().collect();
        (union_ms(&both, span), union_ms(&pauses, span))
    } else {
        (0, 0)
    };
    let idle_ms = span_ms.saturating_sub(busy_ms);
    let owner_work = mission["owner_work"].as_bool().unwrap_or(false);
    let paused_now = pauses.iter().any(|(_, end)| end.is_none());
    json!({
        "mission": mission["mission"],
        "text": mission["text"],
        "hours": milli(span_ms, HOUR_MS),
        "idle_hours": milli(idle_ms, HOUR_MS),
        "paused_hours": milli(paused_ms, HOUR_MS),
        "idle": !owner_work && !paused_now
            && idle_ms.saturating_mul(2) > span_ms.saturating_sub(paused_ms),
        "owner_work": owner_work,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: i64 = 1_793_404_800_000;

    fn at(hours: f64) -> i64 {
        #[allow(clippy::cast_possible_truncation)]
        let offset = (hours * 3_600_000.0) as i64;
        U + offset
    }

    #[test]
    fn fleet_window_parsing_matrix() {
        let now = || Ok(U);
        assert_eq!(
            window_of(Some("7d"), Some("2026-10-31T00:00:00Z"), || panic!(
                "no clock"
            ))
            .unwrap(),
            (
                "7d",
                Window {
                    since: U - 7 * DAY_MS,
                    until: U
                }
            )
        );
        assert_eq!(
            window_of(None, None, now).unwrap(),
            (
                "24h",
                Window {
                    since: U - DAY_MS,
                    until: U
                }
            )
        );
        assert!(matches!(
            window_of(Some("2d"), None, now),
            Err(Failure::Request(_))
        ));
        assert!(matches!(
            window_of(Some("30d"), Some("bad"), now),
            Err(Failure::Request(_))
        ));
    }

    #[test]
    fn fleet_rounding_owner_work_and_pauses_matrix() {
        let w7 = Window {
            since: U - 7 * DAY_MS,
            until: U,
        };
        let a = answer(
            &json!({
                "ladder": {"rules": 1, "model": 3, "dispatcher": 4, "supervisor": 1, "human": 1,
                           "liveness": 1, "spawn-integrate": 1, "owner_gate": 2},
                "interventions": {"command": 1, "resume": 1, "owner_task": 1},
                "outcomes": {"landed": 2, "accepted": 1, "aborted": 1},
                "agent_ms": 26 * HOUR_MS,
                "judgements": {"total": 4, "model_latency_p50_ms": 500.0},
                "missions": [
                    {"mission": 1, "text": "busy", "opened_at_ms": at(-720.0), "closed_at_ms": null,
                     "tasks": [[at(-100.0), at(-90.0)], [at(-60.0), at(-50.0)], [at(-20.0), at(-10.0)], [at(-5.0), null]]},
                    {"mission": 3, "text": "half", "opened_at_ms": at(-10.0), "closed_at_ms": at(-2.0),
                     "tasks": [[at(-6.0), at(-1.0)]]}
                ]
            }),
            "7d",
            w7,
        );
        assert_eq!(
            (
                &a["ladder_extra"],
                &a["human_per_agent_hour"],
                &a["landed_per_day"],
                a["missions"][0]["idle"].as_bool(),
                a["missions"][1]["idle"].as_bool()
            ),
            (
                &json!([["owner_gate", 2], ["spawn-integrate", 1]]),
                &json!(0.038),
                &json!(0.429),
                Some(true),
                Some(false)
            )
        );

        let w1 = Window {
            since: U - DAY_MS,
            until: U,
        };
        let b = answer(
            &json!({
                "missions": [
                    {"mission": 1, "text": "owner", "opened_at_ms": at(-48.0), "closed_at_ms": null, "owner_work": true, "tasks": []},
                    {"mission": 2, "text": "paused", "opened_at_ms": at(-48.0), "closed_at_ms": null, "owner_work": false, "tasks": [], "pauses": [[at(-20.0), null]]},
                    {"mission": 3, "text": "resumed", "opened_at_ms": at(-48.0), "closed_at_ms": null, "owner_work": false, "tasks": [[at(-26.0), at(-22.0)], [at(-14.0), at(-11.0)]], "pauses": [[at(-22.0), at(-10.0)]]},
                ]
            }),
            "24h",
            w1,
        );
        let rows: Vec<(f64, f64, bool)> = b["missions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["idle_hours"].as_f64().unwrap(),
                    m["paused_hours"].as_f64().unwrap(),
                    m["idle"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![(24.0, 0.0, false), (4.0, 20.0, false), (10.0, 12.0, true)]
        );

        let empty = answer(&json!({"ladder": {"human": 2}}), "24h", w1);
        assert_eq!(
            (&empty["human_per_agent_hour"], &empty["agent_hours"]),
            (&Value::Null, &json!(0.0))
        );
    }
}
