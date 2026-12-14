//! The 7-day trends.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::DAY_MS;

const TREND_DAYS: i64 = 7;

pub(crate) fn trend_since(now_ms: i64) -> i64 {
    now_ms.div_euclid(DAY_MS) * DAY_MS - (TREND_DAYS - 1) * DAY_MS
}

pub(crate) fn trends(samples: &Value, now_ms: i64) -> BTreeMap<String, Vec<Value>> {
    let since = trend_since(now_ms);
    let until = since + TREND_DAYS * DAY_MS;
    let mut days: BTreeMap<String, BTreeMap<String, (i64, Value)>> = BTreeMap::new();
    for sample in samples.as_array().into_iter().flatten() {
        let Some(at) = sample["at_ms"]
            .as_i64()
            .filter(|at| *at >= since && *at < until)
        else {
            continue;
        };
        let day = crate::scorecard::time::day_of(at);
        for (key, value) in sample["values"].as_object().into_iter().flatten() {
            if !value.is_number() {
                continue;
            }
            let slot = days.entry(key.clone()).or_default();
            if slot.get(&day).is_none_or(|(kept, _)| *kept <= at) {
                slot.insert(day.clone(), (at, value.clone()));
            }
        }
    }
    days.into_iter()
        .map(|(key, by_day)| {
            (
                key,
                by_day
                    .into_iter()
                    .map(|(day, (_, value))| json!({"day": day, "value": value}))
                    .collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn trend_takes_last_sample_per_utc_day_within_seven_days() {
        const D: i64 = super::DAY_MS;
        let midnight = 20_769 * D;
        let now = midnight + 3_600_000;
        assert_eq!(super::trend_since(now), midnight - 6 * D);
        let samples = json!([
            {"at_ms": midnight - 8 * D, "values": {"a.one": 1}},
            {"at_ms": midnight - 6 * D, "values": {"a.one": 100}},
            {"at_ms": midnight - 6 * D + 1000, "values": {"a.one": 200}},
        ]);
        let t = super::trends(&samples, now);
        assert_eq!(t.get("a.one").map(Vec::len), Some(1));
    }
}
