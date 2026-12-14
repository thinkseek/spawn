//! The observability line.

use serde_json::{Value, json};

use super::{Figure, Line};

#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::serve) struct Observed {
    pub(in crate::serve) cost_total: Value,
    pub(in crate::serve) human_per_agent_hour: Value,
    pub(in crate::serve) needs_you_right: Value,
    pub(in crate::serve) needs_judged: Option<Value>,
    pub(in crate::serve) needs_range_note: Option<String>,
}

pub(in crate::serve) const NEEDS_YOU_RIGHT: &str = "observability.needs_you_right";
pub(super) const WEEK_MS: i64 = 7 * 24 * 3_600_000;
const FEWEST_JUDGED: u32 = 5;
const NOT_MEASURED: &str = "observability.not_measured";

pub(in crate::serve) fn range_note(
    first_ms: Option<i64>,
    value: &Value,
    now_ms: i64,
) -> Option<String> {
    let Some(first) = first_ms.or_else(|| value.is_number().then_some(now_ms)) else {
        return Some("range proposed 7 days after the first judged value".to_string());
    };
    let end = first.saturating_add(WEEK_MS);
    (now_ms < end).then(|| {
        format!(
            "range proposed after {}",
            crate::scorecard::time::day_of(end)
        )
    })
}

pub(in crate::serve) fn judged_share(counts: Option<&Value>) -> (Value, Option<Value>) {
    let Some(counts) = counts else {
        return (Value::Null, None);
    };
    let count = |name: &str| {
        counts[name]
            .as_u64()
            .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    let (fired, judged, right) = (count("fired"), count("judged"), count("right"));
    let value = if judged >= FEWEST_JUDGED {
        json!(f64::from(right) / f64::from(judged))
    } else {
        Value::Null
    };
    (
        value,
        Some(json!({ "fired": fired, "judged": judged, "unjudged": fired.saturating_sub(judged) })),
    )
}

pub(super) fn unpriced_share(total: &Value) -> Value {
    let tokens = &total["tokens"];
    let all: f64 = ["input", "output", "cache_write", "cache_read"]
        .iter()
        .filter_map(|k| tokens[*k].as_f64())
        .sum();
    match total["unpriced_tokens"].as_f64() {
        Some(unpriced) if all > 0.0 => json!(unpriced / all),
        _ => Value::Null,
    }
}

pub(super) fn observability_line(observed: &Observed) -> Line {
    Line {
        name: "observability",
        north_star: Figure {
            judged: observed.needs_judged.clone(),
            range_note: observed.needs_range_note.clone(),
            ..Figure::new(
                NEEDS_YOU_RIGHT,
                "Needs you is right",
                "share",
                observed.needs_you_right.clone(),
            )
        },
        guardrails: vec![
            Figure::new(
                "observability.unpriced_share",
                "Use with no price",
                "share",
                unpriced_share(&observed.cost_total),
            ),
            Figure {
                window: Some("24h"),
                ..Figure::new(
                    "observability.interventions_per_agent_hour",
                    "Human interventions per agent-hour",
                    "ratio",
                    if observed.human_per_agent_hour.is_number() {
                        observed.human_per_agent_hour.clone()
                    } else {
                        Value::Null
                    },
                )
            },
            Figure::new(NOT_MEASURED, "Figures not measured", "count", Value::Null),
        ],
    }
}

pub(super) fn count_not_measured(lines: &mut [Line]) {
    let missing = lines
        .iter()
        .flat_map(Line::figures)
        .filter(|f| f.key != NOT_MEASURED && f.value.is_null())
        .count();
    for figure in lines
        .iter_mut()
        .flat_map(Line::figures_mut)
        .filter(|f| f.key == NOT_MEASURED)
    {
        figure.value = json!(missing);
    }
}

#[cfg(test)]
pub(super) fn needs_you_right(alerts: &Value, now_ms: i64) -> Value {
    let since = now_ms.saturating_sub(WEEK_MS);
    let (mut ended, mut right) = (0_u32, 0_u32);
    for alert in alerts.as_array().into_iter().flatten() {
        if alert["state"] == "notice" || alert["notice"] == true {
            continue;
        }
        let Some(at) = alert["cleared_at_ms"].as_i64() else {
            continue;
        };
        if at < since || at > now_ms {
            continue;
        }
        ended += 1;
        if alert["outcome"] == "cleared" {
            right += 1;
        }
    }
    if ended == 0 {
        Value::Null
    } else {
        json!(f64::from(right) / f64::from(ended))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Observed, lines};
    use super::needs_you_right;
    use serde_json::{Value, json};

    #[test]
    fn observability_window_and_needs_you_right_matrix() {
        let obs = Observed {
            human_per_agent_hour: json!(0.25),
            ..Observed::default()
        };
        let all = lines(&json!({}), &Value::Null, &obs, Value::Null, vec![]);
        assert!(all.iter().any(|l| l.name == "observability"));

        let now = 1_800_000_000_000_i64;
        let alerts = json!([
            {"state": "cleared", "cleared_at_ms": now - 1_000, "outcome": "cleared"},
            {"state": "cleared", "cleared_at_ms": now - 2_000, "outcome": "dismissed"},
            {"state": "notice", "cleared_at_ms": now - 1_000, "outcome": "cleared"},
        ]);
        let ratio = needs_you_right(&alerts, now);
        assert_eq!(ratio, json!(0.5));
    }
}
