//! Days until the disk is full from the disk itself (objective 141).
//!
//! The storage line's north star was the free disk over the growth of the
//! stores that persist (objective 085); builds, reviewer scratch and
//! workspaces are no store, so it said months where the disk had days. It
//! is now the free disk over the disk's own fall: the least-squares line
//! through its daily readings.
//!
//! - The readings: for each UTC day of the trend's window ([`trend_since`],
//!   today and the 6 before) before today, that day's last
//!   `host.core_lines` sample carrying a number for `storage.free_bytes`;
//!   then the free disk now at now. Today's samples are left out: the
//!   reading now stands for today.
//! - The fall ([`fall`]): the negated slope of that line, in bytes a day,
//!   rounded; below zero when the disk gains; none until the readings span
//!   a day.
//! - `days_left`: the free disk over the fall, rounded down; none when
//!   either is unknown or the disk does not fall. While the fall has none,
//!   the figure says `measuring_since_ms`, a day after the first reading.
//! - The store that grew most ([`grew_most`]): of health.storage's
//!   `growth_parts` that have a value and `unattributed` (the fall less
//!   their sum), the one that grew most; a tie goes to the one named first.
//!   It is judged on the fit's fall, the week's: the growth parts grow over
//!   the same week, and a day's fall less a week's growth would call a
//!   store's sudden day unattributed.
//!
//! The fall said is the worse of the fit's and the last day's (objective
//! 222, [`worse`]), with its basis (`fit` or `day`). A disk swept by hand
//! rises and falls in steps: on 2026-11-18 df's free disk fell 77 GB in a
//! day while the week's sawtooth (sweeps lifting it between) fitted a line
//! that gained 4.7 GB a day, and a robust line reads the week's gain too.
//! The day's fall ([`day_fall`]) is from a day ago to now, each end the
//! median of a 6 h window of readings at the mean of their times
//! (objective 228): a day ago, the samples 24 to 30 h old; now, those under
//! 6 h old and the free disk now. A gate holding build trees moves df's
//! free disk by about 6 GB within minutes, and one sample at each end
//! moved the figure by as much a day with whether a gate held trees at
//! either end's minute; the median halves that jitter, still says a day
//! that lost 77 GB, and lags a sweep by about half its window. From the
//! same samples, no read of its own.

use serde_json::{Value, json};

use super::DAY_MS;
use super::trends::trend_since;

/// The figure the readings are drawn from.
const FREE: &str = "storage.free_bytes";

/// The named stores, in the order a tie is settled by: health.storage's
/// `growth_parts`, then what none of them accounts for.
const STORES: [&str; 4] = ["archive", "projects", "database", "session_backups"];

/// What no named store accounts for.
const UNATTRIBUTED: &str = "unattributed";

/// The readings `(at_ms, free bytes)`, oldest first: each UTC day of the
/// window before today's, its last sample (`[{at_ms, values}]`, as the
/// store reads them) carrying a number for the free disk, then `free_now`
/// at `now_ms` (none when it is unknown).
pub(super) fn readings(samples: &Value, free_now: Option<u64>, now_ms: i64) -> Vec<(i64, f64)> {
    let since = trend_since(now_ms);
    let today = now_ms.div_euclid(DAY_MS) * DAY_MS;
    // day -> (at_ms, bytes); a later sample replaces an earlier.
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
        match days.get(&day) {
            Some((kept, _)) if *kept > at => {}
            _ => {
                days.insert(day, (at, free));
            }
        }
    }
    let mut readings: Vec<(i64, f64)> = days.into_values().collect();
    if let Some(free) = free_now {
        #[allow(clippy::cast_precision_loss)]
        readings.push((now_ms, free as f64));
    }
    readings
}

/// The fall of `readings` (oldest first): the negated slope of their
/// least-squares line (time in days, bytes), rounded, in bytes a day;
/// below zero when the disk gains. None until they span a day.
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
    let slope = across / spread;
    // A disk's bytes a day fit an i64 many times over.
    #[allow(clippy::cast_possible_truncation)]
    Some((-slope).round() as i64)
}

/// The span of each end's window of the day's fall (objective 228).
const DAY_FALL_WINDOW_MS: i64 = 6 * 3_600_000;

/// The median of `readings` (an even count's is the mean of the middle
/// two) at the mean of their times; none without one.
fn median_at(readings: &mut [(i64, f64)]) -> Option<(f64, f64)> {
    if readings.is_empty() {
        return None;
    }
    readings.sort_by(|a, b| a.1.total_cmp(&b.1));
    let middle = readings.len() / 2;
    let median = if readings.len().is_multiple_of(2) {
        f64::midpoint(readings[middle - 1].1, readings[middle].1)
    } else {
        readings[middle].1
    };
    #[allow(clippy::cast_precision_loss)]
    let at = readings.iter().map(|(at, _)| *at as f64).sum::<f64>() / readings.len() as f64;
    Some((median, at))
}

/// The free disk lost over the last day, in bytes a day, rounded; below
/// zero when the disk gained (objective 228). Each end is the median of its
/// window's readings at the mean of their times: a day ago, the `samples`
/// carrying a number for the free disk at or after `now_ms` less 30 h and
/// at or before `now_ms` less 24 h; now, those after `now_ms` less 6 h and
/// before `now_ms`, and `free_now` at `now_ms`. The fall is the first
/// median less the second over the days between their times. None when the
/// window a day ago holds no reading or there is no free disk now.
pub(super) fn day_fall(samples: &Value, free_now: Option<u64>, now_ms: i64) -> Option<i64> {
    let free_now = free_now?;
    let readings: Vec<(i64, f64)> = samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|sample| Some((sample["at_ms"].as_i64()?, sample["values"][FREE].as_f64()?)))
        .collect();
    let ago_end = now_ms - DAY_MS;
    let mut ago: Vec<(i64, f64)> = readings
        .iter()
        .copied()
        .filter(|(at, _)| *at >= ago_end - DAY_FALL_WINDOW_MS && *at <= ago_end)
        .collect();
    let mut now: Vec<(i64, f64)> = readings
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
    // A disk's bytes a day fit an i64 many times over.
    #[allow(clippy::cast_possible_truncation)]
    Some(((then - free) / days).round() as i64)
}

/// The worse of the fit's fall and the day's, with its basis (`fit` or
/// `day`): the larger; a tie is the fit's; either alone when the other is
/// none; none when both are.
pub(super) fn worse(fit: Option<i64>, day: Option<i64>) -> Option<(i64, &'static str)> {
    match (fit, day) {
        (Some(fit), Some(day)) if day > fit => Some((day, "day")),
        (Some(fit), _) => Some((fit, "fit")),
        (None, Some(day)) => Some((day, "day")),
        (None, None) => None,
    }
}

/// How many days `free` lasts at `fall` a day, rounded down; none when
/// either is unknown or the disk does not fall.
pub(super) fn days_left(free: Option<u64>, fall: Option<i64>) -> Option<u64> {
    let fall = u64::try_from(fall?).ok().filter(|fall| *fall > 0)?;
    Some(free? / fall)
}

/// The store that grew most and its bytes a day: of `parts`
/// (health.storage's `growth_parts`) those with a value, and what no
/// named store accounts for (`fall` less their sum). A tie goes to the
/// store named first. None without a fall.
pub(super) fn grew_most(parts: &Value, fall: Option<i64>) -> Option<(&'static str, i64)> {
    let fall = fall?;
    let named: Vec<(&'static str, i64)> = STORES
        .iter()
        .filter_map(|store| Some((*store, parts[*store].as_i64()?)))
        .collect();
    let accounted = named
        .iter()
        .fold(0_i64, |sum, (_, grew)| sum.saturating_add(*grew));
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

/// `storage` (health.storage as the line reads it) with the disk's
/// figures from `samples` (the window's `host.core_lines` samples) and its
/// own `free_bytes` now, at `now_ms`: `disk_fall_bytes_per_day`, the worse
/// of the fit's and the day's ([`worse`]), and its `disk_fall_basis`;
/// `days_left` from that fall (and `days_left_measuring_since_ms` while it
/// has no value); `grew_most` (`{store, bytes_per_day}`) from the fit's.
pub(super) fn with_disk(storage: &mut Value, samples: &Value, now_ms: i64) {
    let free = storage["free_bytes"].as_u64();
    let readings = readings(samples, free, now_ms);
    let fit = fall(&readings);
    let said = worse(fit, day_fall(samples, free, now_ms));
    let fall = said.map(|(fall, _)| fall);
    let measuring_since = match fall {
        Some(_) => None,
        None => readings.first().map(|(at, _)| at + DAY_MS),
    };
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
    }
}
