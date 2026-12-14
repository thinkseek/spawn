//! Whether a figure has read 0 for a week (objective 182): leaked test
//! schemas "stays visible until it has read 0 for 7 days, then an alert
//! only". A week at 0 is seen, never assumed: the value now is 0, and the
//! hourly `host.core_lines` samples cover the whole week, each carrying the
//! figure as the number 0. A missing sample is not a zero, nor is one that
//! does not carry the figure as a number.

use serde_json::Value;

use super::DAY_MS;

/// The week a figure must have read 0 over.
const WEEK_MS: i64 = 7 * DAY_MS;

/// The longest the samples may leave uncovered: from the week's start to
/// the oldest, between two of them, and from the newest to now. The loop
/// samples hourly, so two hours allow one late sample, never a missing one.
const GAP_MS: i64 = 2 * 3_600_000;

/// Where the samples the answer, the guardrail step's reading and the
/// hourly sample read start at `now_ms`: a week back, so
/// [`zero_for_a_week`] sees the whole week (the trends and the disk's
/// readings filter their own, shorter windows).
pub(crate) fn samples_since(now_ms: i64) -> i64 {
    now_ms - WEEK_MS
}

/// Whether the figure `key` has read 0 for a week at `now_ms`: its value
/// `now` is 0, and the `host.core_lines` `samples` (`[{at_ms, values}]`)
/// since `now_ms` − 7 × 24 h each carry it as 0, the oldest within
/// [`GAP_MS`] of the week's start, no two more than [`GAP_MS`] apart and
/// the newest within [`GAP_MS`] of now. No sample is no week.
pub(super) fn zero_for_a_week(key: &str, now: &Value, samples: &Value, now_ms: i64) -> bool {
    if now.as_f64() != Some(0.0) {
        return false;
    }
    let since = samples_since(now_ms);
    let mut week: Vec<(i64, bool)> = samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|sample| {
            let at = sample["at_ms"].as_i64()?;
            (since..=now_ms)
                .contains(&at)
                .then(|| (at, sample["values"][key].as_f64() == Some(0.0)))
        })
        .collect();
    if week.is_empty() || week.iter().any(|(_, zero)| !zero) {
        return false;
    }
    week.sort_unstable();
    let mut covered = since;
    for (at, _) in week {
        if at - covered > GAP_MS {
            return false;
        }
        covered = at;
    }
    now_ms - covered <= GAP_MS
}

#[cfg(test)]
mod tests {
    use super::zero_for_a_week;
    use serde_json::json;

    #[test]
    fn quiet_zero_for_a_week_contract() {
        assert!(!zero_for_a_week(
            "a.one",
            &json!(1.0),
            &json!([]),
            1_800_000_000_000
        ));
        assert!(!zero_for_a_week(
            "a.one",
            &json!(0.0),
            &json!([]),
            1_800_000_000_000
        ));
    }
}
