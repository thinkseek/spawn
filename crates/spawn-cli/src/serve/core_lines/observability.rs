//! The observability line.

use serde_json::{Value, json};

use super::{Figure, Line};

/// What the observability line reads besides the answer itself: the 7-day
/// cost window's `total`, the Home card's human interventions per
/// agent-hour (`human_per_agent_hour`: `/api/interventions?window=24h`'s
/// `per_agent_hour`, objective 100), and the north star "Needs you is right"
/// and what it is read from (`needs_judged`, `{fired, judged, unjudged}`;
/// `None` when not read), both from [`judged_share`] (objective 148), and
/// why its range is held, from [`range_note`] (objective 181).
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::serve) struct Observed {
    pub(in crate::serve) cost_total: Value,
    pub(in crate::serve) human_per_agent_hour: Value,
    pub(in crate::serve) needs_you_right: Value,
    pub(in crate::serve) needs_judged: Option<Value>,
    pub(in crate::serve) needs_range_note: Option<String>,
}

/// The key of "Needs you is right" (U2).
pub(in crate::serve) const NEEDS_YOU_RIGHT: &str = "observability.needs_you_right";

/// Why "Needs you is right" takes no range yet (objective 181): its range is
/// proposed after a week of judged data, which starts at `first_ms`, the
/// first hourly `host.core_lines` sample carrying it as a number, or at
/// `now_ms` when it has a `value` no sample carries yet. Before any value,
/// "range proposed 7 days after the first judged value"; during the week,
/// "range proposed after <YYYY-MM-DD>", the week's end in UTC; after it,
/// none, and the ranges file's range applies.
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

/// The fewest needs judged for "Needs you is right" to have a value.
const FEWEST_JUDGED: u32 = 5;

/// "Needs you is right" (objective 148) from the store's count of the needs
/// fired in the last 7 days, `{fired, judged, right}` (`None` when not
/// read): right ÷ judged, null while fewer than [`FEWEST_JUDGED`] are
/// judged; and what it is read from, `{fired, judged, unjudged}` (unjudged
/// = fired − judged), `None` when not read. A need nobody judged counts
/// neither way, and a clearing is never evidence.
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
    let said = json!({
        "fired": fired,
        "judged": judged,
        "unjudged": fired.saturating_sub(judged),
    });
    let value = if judged >= FEWEST_JUDGED {
        json!(f64::from(right) / f64::from(judged))
    } else {
        Value::Null
    };
    (value, Some(said))
}

/// The share of `total`'s tokens (input, output, cache write and cache
/// read) that no price covers: null with no tokens.
pub(super) fn unpriced_share(total: &Value) -> Value {
    let tokens = &total["tokens"];
    let all: f64 = ["input", "output", "cache_write", "cache_read"]
        .iter()
        .filter_map(|count| tokens[*count].as_f64())
        .sum();
    match total["unpriced_tokens"].as_f64() {
        Some(unpriced) if all > 0.0 => json!(unpriced / all),
        _ => Value::Null,
    }
}

/// The key of the count of figures not measured.
const NOT_MEASURED: &str = "observability.not_measured";

/// The observability line (objective 088): its count not measured is set by
/// [`count_not_measured`] once every line is built.
pub(super) fn observability_line(observed: &Observed) -> Line {
    Line {
        name: "observability",
        north_star: Figure {
            // What the share is read from, said beside it (objective 148).
            judged: observed.needs_judged.clone(),
            // No range in its first week of judged data (objective 181).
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
                // The Home card's figure over its 24 h, said beside it.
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
            Figure::not_collected(NOT_MEASURED, "Figures not measured", "count"),
        ],
    }
}

/// Sets the count of figures not measured: those of `lines` with no value,
/// the count itself left out.
pub(super) fn count_not_measured(lines: &mut [Line]) {
    let missing = lines
        .iter()
        .flat_map(|line| std::iter::once(&line.north_star).chain(&line.guardrails))
        .filter(|figure| figure.key != NOT_MEASURED && figure.value.is_null())
        .count();
    for figure in lines
        .iter_mut()
        .flat_map(|line| std::iter::once(&mut line.north_star).chain(&mut line.guardrails))
        .filter(|figure| figure.key == NOT_MEASURED)
    {
        figure.value = json!(missing);
    }
}

/// The window of the observability north star: the needs fired in the last
/// 7 days.
pub(super) const WEEK_MS: i64 = 7 * 24 * 3_600_000;

/// "Needs you is right" (objective 092): of the alerts (not notices) that
/// ended in the 7 days up to `now_ms` (`cleared_at_ms` in the window), the
/// share whose outcome is "cleared", their condition cleared them rather
/// than the owner judging them false, stale or a duplicate; null with none.
/// `alerts` are rows as `/api/alerts` gives them. Not read live until A23
/// replaces it: a condition clearing is not evidence the alert was right.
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
