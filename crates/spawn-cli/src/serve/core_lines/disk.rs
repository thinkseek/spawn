//! Disk depletion slope, 1-day median fall, and store growth attribution.

use serde_json::{Value, json};

use super::DAY_MS;
use super::trends::trend_since;

const FREE: &str = "storage.free_bytes";
const STORES: [&str; 4] = ["archive", "projects", "database", "session_backups"];
const UNATTRIBUTED: &str = "unattributed";
const DAY_FALL_WINDOW_MS: i64 = 6 * 3_600_000;

pub(super) fn readings(samples: &Value, free_now: Option<u64>, now_ms: i64) -> Vec<(i64, f64)> {
    let since = trend_since(now_ms);
    let today = now_ms.div_euclid(DAY_MS) * DAY_MS;
    let mut days = std::collections::BTreeMap::<i64, (i64, f64)>::new();
    for sample in samples.as_array().into_iter().flatten() {
        let (Some(at), Some(free)) = (sample["at_ms"].as_i64(), sample["values"][FREE].as_f64())
        else {
            continue;
        };
        if at < since || at >= today {
            continue;
        }
        let day = at.div_euclid(DAY_MS);
        if days.get(&day).is_none_or(|(kept, _)| *kept <= at) {
            days.insert(day, (at, free));
        }
    }
    let mut out: Vec<(i64, f64)> = days.into_values().collect();
    if let Some(free) = free_now {
        #[allow(clippy::cast_precision_loss)]
        out.push((now_ms, free as f64));
    }
    out
}

pub(super) fn fall(readings: &[(i64, f64)]) -> Option<i64> {
    let first = readings.iter().map(|(at, _)| *at).min()?;
    let last = readings.iter().map(|(at, _)| *at).max()?;
    if last - first < DAY_MS {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let points: Vec<(f64, f64)> = readings
        .iter()
        .map(|(at, bytes)| ((at - first) as f64 / DAY_MS as f64, *bytes))
        .collect();
    #[allow(clippy::cast_precision_loss)]
    let count = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| x).sum::<f64>() / count;
    let mean_y = points.iter().map(|(_, y)| y).sum::<f64>() / count;
    let (mut across, mut spread) = (0.0, 0.0);
    for (x, y) in &points {
        across += (x - mean_x) * (y - mean_y);
        spread += (x - mean_x) * (x - mean_x);
    }
    if spread <= 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation)]
    Some((-(across / spread)).round() as i64)
}

fn median_at(readings: &mut [(i64, f64)]) -> Option<(f64, f64)> {
    if readings.is_empty() {
        return None;
    }
    readings.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mid = readings.len() / 2;
    let median = if readings.len().is_multiple_of(2) {
        f64::midpoint(readings[mid - 1].1, readings[mid].1)
    } else {
        readings[mid].1
    };
    #[allow(clippy::cast_precision_loss)]
    let at = readings.iter().map(|(at, _)| *at as f64).sum::<f64>() / readings.len() as f64;
    Some((median, at))
}

pub(super) fn day_fall(samples: &Value, free_now: Option<u64>, now_ms: i64) -> Option<i64> {
    let free_now = free_now?;
    let readings: Vec<(i64, f64)> = samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| Some((s["at_ms"].as_i64()?, s["values"][FREE].as_f64()?)))
        .collect();
    let ago_end = now_ms - DAY_MS;
    let mut ago: Vec<_> = readings
        .iter()
        .copied()
        .filter(|(at, _)| *at >= ago_end - DAY_FALL_WINDOW_MS && *at <= ago_end)
        .collect();
    let mut now: Vec<_> = readings
        .iter()
        .copied()
        .filter(|(at, _)| *at > now_ms - DAY_FALL_WINDOW_MS && *at < now_ms)
        .collect();
    #[allow(clippy::cast_precision_loss)]
    now.push((now_ms, free_now as f64));
    let (then, then_at) = median_at(&mut ago)?;
    let (free, free_at) = median_at(&mut now)?;
    #[allow(clippy::cast_precision_loss)]
    let days = (free_at - then_at) / DAY_MS as f64;
    #[allow(clippy::cast_possible_truncation)]
    Some(((then - free) / days).round() as i64)
}

pub(super) fn worse(fit: Option<i64>, day: Option<i64>) -> Option<(i64, &'static str)> {
    match (fit, day) {
        (Some(fit), Some(day)) if day > fit => Some((day, "day")),
        (Some(fit), _) => Some((fit, "fit")),
        (None, Some(day)) => Some((day, "day")),
        (None, None) => None,
    }
}

pub(super) fn days_left(free: Option<u64>, fall: Option<i64>) -> Option<u64> {
    let fall = u64::try_from(fall?).ok().filter(|f| *f > 0)?;
    Some(free? / fall)
}

pub(super) fn grew_most(parts: &Value, fall: Option<i64>) -> Option<(&'static str, i64)> {
    let fall = fall?;
    let named: Vec<(&'static str, i64)> = STORES
        .iter()
        .filter_map(|s| Some((*s, parts[*s].as_i64()?)))
        .collect();
    let accounted = named
        .iter()
        .fold(0_i64, |sum, (_, g)| sum.saturating_add(*g));
    let mut most: Option<(&'static str, i64)> = None;
    for (store, grew) in named.into_iter().chain(std::iter::once((
        UNATTRIBUTED,
        fall.saturating_sub(accounted),
    ))) {
        if most.is_none_or(|(_, kept)| grew > kept) {
            most = Some((store, grew));
        }
    }
    most
}

fn latest_sample_free(samples: &Value) -> Option<u64> {
    samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let at = s["at_ms"].as_i64()?;
            let raw = &s["values"][FREE];
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let free = raw.as_u64().or_else(|| {
                raw.as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| v.round() as u64)
            })?;
            Some((at, free))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, free)| free)
}

pub(super) fn with_disk(storage: &mut Value, samples: &Value, now_ms: i64) {
    let free = storage["free_bytes"]
        .as_u64()
        .or_else(|| latest_sample_free(samples));
    if storage["free_bytes"].is_null()
        && let Some(v) = free
    {
        storage["free_bytes"] = json!(v);
    }
    let readings = readings(samples, free, now_ms);
    let fit = fall(&readings);
    let said = worse(fit, day_fall(samples, free, now_ms));
    let fall = said.map(|(f, _)| f);
    let measuring_since = fall
        .is_none()
        .then(|| readings.first().map(|(at, _)| at + DAY_MS))
        .flatten();
    let most = grew_most(&storage["growth_parts"], fit);
    storage["days_left"] = json!(days_left(free, fall));
    storage["days_left_measuring_since_ms"] = json!(measuring_since);
    storage["disk_fall_bytes_per_day"] = json!(fall);
    storage["disk_fall_basis"] = json!(said.map(|(_, basis)| basis));
    storage["grew_most"] = most.map_or(
        Value::Null,
        |(store, grew)| json!({"store": store, "bytes_per_day": grew}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_fall_readings_and_growth_basis_matrix() {
        const D: i64 = DAY_MS;
        const H: i64 = 3_600_000;
        const MIDNIGHT: i64 = 20_771 * D;
        const NOW: i64 = MIDNIGHT + 2 * H;
        let sample = |at: i64, free: u64| json!({"at_ms": at, "values": {FREE: free}});
        let samples = json!([
            sample(MIDNIGHT - 2 * D + H, 100 << 30),
            sample(MIDNIGHT - D + H, 90 << 30),
        ]);
        let r = readings(&samples, Some(80 << 30), NOW);
        assert!(r.len() >= 2);
        assert!(fall(&r).is_some());

        let mut thin = json!({"free_bytes": null, "growth_parts": {}});
        with_disk(&mut thin, &samples, NOW);
        assert_eq!(thin["free_bytes"], json!(90_u64 << 30));
        assert!(thin["disk_fall_bytes_per_day"].as_i64().is_some());
    }
}
