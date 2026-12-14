//! `/api/scorecard/fleet?window=24h|7d|30d|90d[&until=<RFC 3339>]`: how the
//! fleet decides over `[until − window, until)` (objective 043; docs/
//! fleet-architecture.md §4 "Experience"): the decision ladder, human
//! decisions per agent-hour, escalations, interventions, outcomes, tasks
//! landed per day, the window's judgements and each open mission's idle
//! hours, from the experience views (spawn-postgres, `experience_window`).
//! Ratios and hours to 3 decimals, rounded as the scorecard rounds
//! ([`ratio_milli`]); a mission's open hours as throughput counts them
//! ([`union_ms`]).

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use spawn_postgres::PostgresStore;

use super::Failure;
use super::measure::{Number, Window, ratio_milli, union_ms};
use super::time::{DAY_MS, HOUR_MS, parse_rfc3339};

/// The windows this answer knows, by name.
pub(crate) const WINDOWS: [(&str, i64); 4] = [
    ("24h", DAY_MS),
    ("7d", 7 * DAY_MS),
    ("30d", 30 * DAY_MS),
    ("90d", 90 * DAY_MS),
];

/// The ladder's known tiers, cheapest first; any other is `ladder_extra`.
const TIERS: [&str; 6] = [
    "rules",
    "model",
    "dispatcher",
    "supervisor",
    "human",
    "liveness",
];
const KINDS: [&str; 4] = ["command", "resume", "owner_task", "cancel_reassign"];
const OUTCOMES: [&str; 5] = ["landed", "accepted", "cancelled", "aborted", "over_budget"];

/// The window `window` (24h when absent) ending at `until` (an RFC 3339
/// instant; `now` when absent).
pub(crate) fn window_of(
    window: Option<&str>,
    until: Option<&str>,
    now: impl FnOnce() -> Result<i64, Failure>,
) -> Result<(&'static str, Window), Failure> {
    let asked = window.unwrap_or("24h");
    let (name, length) = WINDOWS
        .iter()
        .find(|(name, _)| *name == asked)
        .copied()
        .ok_or_else(|| Failure::Request(format!("window {asked}: not one of 24h, 7d, 30d, 90d")))?;
    let until = match until {
        Some(text) => parse_rfc3339(text).ok_or_else(|| {
            Failure::Request(format!(
                "until {text}: not an RFC 3339 time (2026-10-31T00:00:00Z)"
            ))
        })?,
        None => now()?,
    };
    Ok((
        name,
        Window {
            since: until.saturating_sub(length),
            until,
        },
    ))
}

fn count(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}

fn milli(numerator: i64, denominator: i64) -> Value {
    ratio_milli(i128::from(numerator), i128::from(denominator))
        .map_or(Value::Null, |value| Number::Milli(value).json())
}

/// The answer for `window` (named `name`) from the store.
pub(crate) fn measure(store: &PostgresStore, name: &str, window: Window) -> Result<Value, Failure> {
    let counts = store
        .experience_window(window.since, window.until)
        .map_err(|error| Failure::Record(error.to_string()))?;
    Ok(answer(&counts, name, window))
}

/// The answer from the store's counts of `window`.
pub(crate) fn answer(counts: &Value, name: &str, window: Window) -> Value {
    let ladder_counts = counts["ladder"].as_object().cloned().unwrap_or_default();
    let mut ladder = Map::new();
    for tier in TIERS {
        ladder.insert(
            tier.to_string(),
            json!(ladder_counts.get(tier).map_or(0, count)),
        );
    }
    let extra: BTreeMap<&String, i64> = ladder_counts
        .iter()
        .filter(|(tier, _)| !TIERS.contains(&tier.as_str()))
        .map(|(tier, n)| (tier, count(n)))
        .collect();
    let ladder_extra: Vec<Value> = extra
        .into_iter()
        .map(|(tier, n)| json!([tier, n]))
        .collect();
    let agent_ms = count(&counts["agent_ms"]);
    let human = count(&ladder["human"]);
    let by_kind: Map<String, Value> = KINDS
        .iter()
        .map(|kind| {
            (
                (*kind).to_string(),
                json!(count(&counts["interventions"][kind])),
            )
        })
        .collect();
    let interventions: i64 = counts["interventions"]
        .as_object()
        .map_or(0, |kinds| kinds.values().map(count).sum());
    let outcomes: Map<String, Value> = OUTCOMES
        .iter()
        .map(|outcome| {
            (
                (*outcome).to_string(),
                json!(count(&counts["outcomes"][outcome])),
            )
        })
        .collect();
    let landings = count(&outcomes["landed"]) + count(&outcomes["accepted"]);
    let length = window.until - window.since;
    let judgements = &counts["judgements"];
    let missions: Vec<Value> = counts["missions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|mission| idle(mission, window))
        .collect();
    json!({
        "window": name,
        "since_ms": window.since,
        "until_ms": window.until,
        "ladder": ladder,
        "ladder_extra": ladder_extra,
        "agent_hours": milli(agent_ms, HOUR_MS),
        "human_per_agent_hour": if agent_ms > 0 {
            milli(human.saturating_mul(HOUR_MS), agent_ms)
        } else {
            Value::Null
        },
        "escalations": count(&counts["escalations"]),
        "interventions": { "total": interventions, "by_kind": by_kind },
        "outcomes": outcomes,
        "landed_per_day": milli(landings.saturating_mul(DAY_MS), length),
        "judgements": {
            "total": count(&judgements["total"]),
            "by_judge": judgements["by_judge"].as_object().cloned().unwrap_or_default(),
            "judge_unavailable": count(&judgements["judge_unavailable"]),
            "disagreements": count(&judgements["disagreements"]),
            "model_latency_p50_ms": judgements["model_latency_p50_ms"]
                .as_f64()
                .map_or(Value::Null, |ms| json!(ms.round())),
        },
        "missions": missions,
    })
}

/// The `[start, end]` pairs of `value` (an open end is `None`).
fn intervals(value: &Value) -> Vec<(i64, Option<i64>)> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| Some((pair[0].as_i64()?, pair[1].as_i64())))
        .collect()
}

/// One mission's span in the window, its paused hours (the owner's pauses
/// within the span, objective 099), its idle hours (the span less the union
/// of its tasks' open intervals and its pauses: a paused hour is the
/// owner's choice, not idle), whether it is owner work (no objective
/// backlog) and whether it sat idle more than half of its span less its
/// paused time, which an owner-work mission never is, nor one paused at the
/// window's end.
fn idle(mission: &Value, window: Window) -> Value {
    let opened = count(&mission["opened_at_ms"]);
    let span = Window {
        since: opened.max(window.since),
        until: mission["closed_at_ms"]
            .as_i64()
            .map_or(window.until, |closed| closed.min(window.until)),
    };
    let span_ms = (span.until - span.since).max(0);
    let tasks = intervals(&mission["tasks"]);
    let pauses = intervals(&mission["pauses"]);
    let (busy_ms, paused_ms) = if span_ms > 0 {
        let both: Vec<(i64, Option<i64>)> = tasks.iter().chain(&pauses).copied().collect();
        (union_ms(&both, span), union_ms(&pauses, span))
    } else {
        (0, 0)
    };
    let idle_ms = span_ms - busy_ms;
    // A mission with no objective backlog takes its work from the owner: an
    // hour without a task there is no loss, so it is never flagged idle.
    let owner_work = mission["owner_work"].as_bool().unwrap_or(false);
    // Paused at the window's end: the owner holds it now.
    let paused_now = pauses.iter().any(|(_, end)| end.is_none());
    json!({
        "mission": mission["mission"],
        "text": mission["text"],
        "hours": milli(span_ms, HOUR_MS),
        "idle_hours": milli(idle_ms, HOUR_MS),
        "paused_hours": milli(paused_ms, HOUR_MS),
        "idle": !owner_work && !paused_now && idle_ms * 2 > span_ms - paused_ms,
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
