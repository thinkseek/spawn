//! 5-field cron parsing, DST-aware wall-clock slot enumeration, interval slots,

use serde::{Deserialize, Serialize};

use super::tz::{
    CivilDateTime, LocalResolution, MS_PER_MIN, MS_PER_SEC, TimeZoneSpec, days_from_civil,
    days_in_month, weekday_of,
};

/// Grace window within which a due slot is considered on-time rather than
pub const DEFAULT_ON_TIME_GRACE_MS: i64 = MS_PER_MIN;

/// How missed schedule slots after downtime are handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MisfirePolicy {
    /// Drop all missed slots during downtime; fire 0 catch-ups.
    Skip {},
    /// Collapse any number of missed slots during downtime into exactly 1
    CatchUpOnce {},
}

impl MisfirePolicy {
    /// Wire/SQL string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip {} => "skip",
            Self::CatchUpOnce {} => "catch_up_once",
        }
    }

    /// Parse from SQL/CLI string.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "skip" => Ok(Self::Skip {}),
            "catch_up_once" => Ok(Self::CatchUpOnce {}),
            other => Err(format!(
                "invalid misfire policy '{other}' (expected skip or catch_up_once)"
            )),
        }
    }
}

/// One resolved scheduled slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledSlot {
    /// UTC epoch milliseconds when this slot becomes due.
    pub fire_ms: i64,
    /// Canonical slot key (local wall-clock label for cron, UTC epoch ms for interval).
    pub slot_key: String,
    /// DST classification of this slot (`Unique`, `SpringGap`, or `FallOverlap`).
    pub resolution: LocalResolution,
    /// Whether this slot is being fired as a downtime catch-up.
    pub is_catch_up: bool,
}

/// Result of evaluating due slots between `after_ms` and `now_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotEvaluation {
    /// Slots to fire now (0 or 1 after downtime under `Skip` / `CatchUpOnce`).
    pub to_fire: Vec<ScheduledSlot>,
    /// Slot keys intentionally skipped due to misfire policy.
    pub skipped_slots: Vec<String>,
    /// New watermark to persist so restarts never replay evaluated slots.
    pub new_watermark_ms: i64,
    /// Next future slot due timestamp strictly after `now_ms`.
    pub next_due_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DayMatchMode {
    AllDays,
    EitherRestricted,
}

/// Parsed 5-field cron expression (`minute hour day-of-month month day-of-week`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    minutes: Vec<u8>,
    hours: Vec<u8>,
    days: Vec<u8>,
    months: Vec<u8>,
    weekdays: Vec<u8>,
    day_mode: DayMatchMode,
}

impl CronExpr {
    /// Parse a standard 5-field cron expression.
    pub fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "cron expression must have 5 fields (min hour dom month dow), got {}",
                fields.len()
            ));
        }
        let minutes = parse_field(fields[0], 0, 59, false)?;
        let hours = parse_field(fields[1], 0, 23, false)?;
        let days = parse_field(fields[2], 1, 31, false)?;
        let months = parse_field(fields[3], 1, 12, false)?;
        let weekdays = parse_field(fields[4], 0, 7, true)?;
        let day_mode = if fields[2] != "*" && fields[4] != "*" {
            DayMatchMode::EitherRestricted
        } else {
            DayMatchMode::AllDays
        };
        Ok(Self {
            minutes,
            hours,
            days,
            months,
            weekdays,
            day_mode,
        })
    }

    fn matches_date(&self, year: i32, month: u8, day: u8) -> bool {
        if !self.months.contains(&month) {
            return false;
        }
        let month_day_ok = self.days.contains(&day);
        let weekday_ok = self.weekdays.contains(&weekday_of(year, month, day));
        match self.day_mode {
            DayMatchMode::EitherRestricted => month_day_ok || weekday_ok,
            DayMatchMode::AllDays => month_day_ok && weekday_ok,
        }
    }

    /// Enumerate all slots whose UTC fire instant lies in `(after_ms, until_ms]`.
    pub fn slots_in_window(
        &self,
        tz: &TimeZoneSpec,
        after_ms: i64,
        until_ms: i64,
    ) -> Vec<ScheduledSlot> {
        if until_ms <= after_ms {
            return Vec::new();
        }
        let start_local = tz.utc_ms_to_local(after_ms.saturating_sub(86_400 * MS_PER_SEC));
        let end_local = tz.utc_ms_to_local(until_ms.saturating_add(86_400 * MS_PER_SEC));
        let start_day = days_from_civil(start_local.year, start_local.month, start_local.day);
        let end_day = days_from_civil(end_local.year, end_local.month, end_local.day);
        let mut out = Vec::new();
        for z in start_day..=end_day {
            let (year, month, day) = super::tz::civil_from_days(z);
            if !self.matches_date(year, month, day) {
                continue;
            }
            for &hour in &self.hours {
                for &minute in &self.minutes {
                    let local = CivilDateTime {
                        year,
                        month,
                        day,
                        hour,
                        minute,
                        second: 0,
                    };
                    let resolution = tz.resolve_local(local);
                    let fire_ms = resolution.fire_epoch_ms();
                    if fire_ms > after_ms && fire_ms <= until_ms {
                        out.push(ScheduledSlot {
                            fire_ms,
                            slot_key: local.slot_label(tz.name()),
                            resolution,
                            is_catch_up: false,
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| a.fire_ms.cmp(&b.fire_ms).then(a.slot_key.cmp(&b.slot_key)));
        out.dedup_by(|a, b| a.slot_key == b.slot_key);
        out
    }

    /// Find the earliest UTC fire instant strictly greater than `after_ms`.
    pub fn next_after(&self, tz: &TimeZoneSpec, after_ms: i64) -> Option<i64> {
        let start_local = tz.utc_ms_to_local(after_ms.saturating_sub(86_400 * MS_PER_SEC));
        let start_day = days_from_civil(start_local.year, start_local.month, start_local.day);
        for offset in 0..=(366 * 8) {
            let (year, month, day) = super::tz::civil_from_days(start_day + offset);
            if day > days_in_month(year, month) || !self.matches_date(year, month, day) {
                continue;
            }
            let mut best: Option<i64> = None;
            for &hour in &self.hours {
                for &minute in &self.minutes {
                    let local = CivilDateTime {
                        year,
                        month,
                        day,
                        hour,
                        minute,
                        second: 0,
                    };
                    let fire_ms = tz.resolve_local(local).fire_epoch_ms();
                    if fire_ms > after_ms {
                        best = Some(best.map_or(fire_ms, |prev| prev.min(fire_ms)));
                    }
                }
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }
}

const SMALL_CRON_WINDOW_MS: i64 = 17 * 3_600_000;

/// Evaluate a cron schedule from `watermark_ms` to `now_ms` under `misfire`.
pub fn evaluate_cron(
    expr: &CronExpr,
    tz: &TimeZoneSpec,
    watermark_ms: i64,
    now_ms: i64,
    misfire: MisfirePolicy,
    on_time_grace_ms: i64,
) -> SlotEvaluation {
    if now_ms <= watermark_ms {
        return SlotEvaluation {
            to_fire: Vec::new(),
            skipped_slots: Vec::new(),
            new_watermark_ms: watermark_ms,
            next_due_ms: expr.next_after(tz, watermark_ms),
        };
    }
    let next_due_ms = expr.next_after(tz, now_ms);
    if now_ms.saturating_sub(watermark_ms) <= SMALL_CRON_WINDOW_MS {
        let due = expr.slots_in_window(tz, watermark_ms, now_ms);
        return apply_misfire(
            due,
            watermark_ms,
            now_ms,
            misfire,
            on_time_grace_ms,
            next_due_ms,
        );
    }
    let mut latest = None;
    for bits in 0..=17 {
        let span = 3_600_000_i64.saturating_mul(1_i64 << bits);
        let mut window = expr.slots_in_window(tz, now_ms.saturating_sub(span), now_ms);
        if let Some(slot) = window.pop() {
            latest = Some(slot);
            break;
        }
    }
    let latest = latest.filter(|slot| slot.fire_ms > watermark_ms);
    let (mut chosen, mut skipped) = (None, Vec::new());
    if let Some(mut slot) = latest {
        let on_time = now_ms.saturating_sub(slot.fire_ms) <= on_time_grace_ms;
        if on_time || matches!(misfire, MisfirePolicy::CatchUpOnce {}) {
            slot.is_catch_up = !on_time;
            chosen = Some(slot);
        } else {
            skipped.push(slot.slot_key);
        }
    }
    let to_fire: Vec<_> = chosen.into_iter().collect();
    let new_watermark_ms = to_fire
        .first()
        .map_or(now_ms, |s| s.fire_ms)
        .max(watermark_ms);
    SlotEvaluation {
        to_fire,
        skipped_slots: skipped,
        new_watermark_ms,
        next_due_ms,
    }
}

/// Evaluate a fixed-interval schedule (`every_secs` anchored at `anchor_ms`)
pub fn evaluate_interval(
    every_secs: u64,
    anchor_ms: i64,
    watermark_ms: i64,
    now_ms: i64,
    misfire: MisfirePolicy,
    on_time_grace_ms: i64,
) -> Result<SlotEvaluation, String> {
    if every_secs == 0 {
        return Err("interval every_secs must be > 0".to_string());
    }
    let step_ms = i64::try_from(every_secs)
        .ok()
        .and_then(|s| s.checked_mul(MS_PER_SEC))
        .ok_or_else(|| "interval overflows i64 milliseconds".to_string())?;
    let effective_after = watermark_ms.max(anchor_ms.saturating_sub(1));
    let first_k = if effective_after < anchor_ms {
        0
    } else {
        (effective_after.saturating_sub(anchor_ms))
            .div_euclid(step_ms)
            .saturating_add(1)
    };
    if now_ms <= effective_after {
        return Ok(SlotEvaluation {
            to_fire: Vec::new(),
            skipped_slots: Vec::new(),
            new_watermark_ms: watermark_ms,
            next_due_ms: Some(anchor_ms.saturating_add(first_k.saturating_mul(step_ms))),
        });
    }
    let last_k = (now_ms.saturating_sub(anchor_ms)).div_euclid(step_ms);
    let mut due = Vec::new();
    if last_k >= first_k {
        let start_k = first_k.max(last_k.saturating_sub(1023));
        for k in start_k..=last_k {
            let fire_ms = anchor_ms.saturating_add(k.saturating_mul(step_ms));
            due.push(ScheduledSlot {
                fire_ms,
                slot_key: format!("epoch:{fire_ms}"),
                resolution: LocalResolution::Unique { epoch_ms: fire_ms },
                is_catch_up: false,
            });
        }
    }
    let next_due = anchor_ms.saturating_add(last_k.saturating_add(1).saturating_mul(step_ms));
    let effective_grace = on_time_grace_ms.min((step_ms / 2).max(1));
    Ok(apply_misfire(
        due,
        watermark_ms,
        now_ms,
        misfire,
        effective_grace,
        Some(next_due),
    ))
}

fn apply_misfire(
    due: Vec<ScheduledSlot>,
    watermark_ms: i64,
    now_ms: i64,
    misfire: MisfirePolicy,
    on_time_grace_ms: i64,
    next_due_ms: Option<i64>,
) -> SlotEvaluation {
    if due.is_empty() {
        return SlotEvaluation {
            to_fire: Vec::new(),
            skipped_slots: Vec::new(),
            new_watermark_ms: watermark_ms.max(now_ms),
            next_due_ms,
        };
    }
    let (mut on_time, mut missed): (Vec<_>, Vec<_>) = due
        .into_iter()
        .partition(|s| now_ms.saturating_sub(s.fire_ms) <= on_time_grace_ms);
    let (chosen, rest) = if let Some(latest) = on_time.pop() {
        (
            Some(latest),
            missed.into_iter().chain(on_time).collect::<Vec<_>>(),
        )
    } else {
        match misfire {
            MisfirePolicy::Skip {} => (None, missed),
            MisfirePolicy::CatchUpOnce {} => {
                let latest = missed.pop().map(|mut s| {
                    s.is_catch_up = true;
                    s
                });
                (latest, missed)
            }
        }
    };
    let new_watermark_ms = chosen
        .as_ref()
        .map_or(now_ms, |s| s.fire_ms)
        .max(watermark_ms);
    SlotEvaluation {
        to_fire: chosen.into_iter().collect(),
        skipped_slots: rest.into_iter().map(|s| s.slot_key).collect(),
        new_watermark_ms,
        next_due_ms,
    }
}

fn parse_field(field: &str, min: u8, max: u8, normalize_dow: bool) -> Result<Vec<u8>, String> {
    if field.is_empty() {
        return Err("empty cron field".to_string());
    }
    let mut values = Vec::new();
    for part in field.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step_val: u8 = s
                    .parse()
                    .map_err(|_| format!("invalid cron step '{s}' in '{field}'"))?;
                if step_val == 0 {
                    return Err(format!("cron step must be > 0 in '{field}'"));
                }
                (r, step_val)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, if normalize_dow { 6 } else { max })
        } else if let Some((a, b)) = range_part.split_once('-') {
            let lo: u8 = a
                .parse()
                .map_err(|_| format!("invalid cron bound '{a}' in '{field}'"))?;
            let hi: u8 = b
                .parse()
                .map_err(|_| format!("invalid cron bound '{b}' in '{field}'"))?;
            if lo < min || hi > max || lo > hi {
                return Err(format!("cron range '{range_part}' outside {min}..={max}"));
            }
            (lo, hi)
        } else {
            let single: u8 = range_part
                .parse()
                .map_err(|_| format!("invalid cron value '{range_part}' in '{field}'"))?;
            if single < min || single > max {
                return Err(format!("cron value {single} outside {min}..={max}"));
            }
            if part.contains('/') {
                (single, if normalize_dow { 6 } else { max })
            } else {
                (single, single)
            }
        };
        let mut cur = start;
        while cur <= end {
            let v = if normalize_dow && cur == 7 { 0 } else { cur };
            if !values.contains(&v) {
                values.push(v);
            }
            match cur.checked_add(step) {
                Some(next) if next <= end => cur = next,
                _ => break,
            }
        }
    }
    values.sort_unstable();
    if values.is_empty() {
        return Err(format!("cron field '{field}' matched no values"));
    }
    Ok(values)
}

#[cfg(test)]
#[path = "schedule_tests.rs"]
mod tests;
