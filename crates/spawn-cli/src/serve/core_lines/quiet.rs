//! Seven-day zero-reading check for figure demotion.

use serde_json::Value;

use super::DAY_MS;

const WEEK_MS: i64 = 7 * DAY_MS;
const GAP_MS: i64 = 2 * 3_600_000;

pub(crate) fn samples_since(now_ms: i64) -> i64 {
    now_ms - WEEK_MS
}

pub(super) fn zero_for_a_week(key: &str, now: &Value, samples: &Value, now_ms: i64) -> bool {
    if now.as_f64() != Some(0.0) {
        return false;
    }
    let since = samples_since(now_ms);
    let mut week: Vec<(i64, bool)> = samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let at = s["at_ms"].as_i64()?;
            (since..=now_ms)
                .contains(&at)
                .then(|| (at, s["values"][key].as_f64() == Some(0.0)))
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
