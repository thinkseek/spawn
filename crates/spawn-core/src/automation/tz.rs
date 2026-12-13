//! Pure, IO-free IANA timezone, TZif v2/v3, and POSIX TZ rule resolution.
//!
//! Supports UTC, fixed offsets (`+08:00`, `-05:00`), common IANA zones with
//! built-in POSIX DST rules, and arbitrary IANA zones via caller-supplied
//! TZif v2/v3 bytes (for example from `/usr/share/zoneinfo/<name>`).

use serde::{Deserialize, Serialize};

/// Milliseconds per second.
pub const MS_PER_SEC: i64 = 1_000;
/// Milliseconds per minute.
pub const MS_PER_MIN: i64 = 60_000;
/// Seconds per day.
const SECS_PER_DAY: i64 = 86_400;

/// Civil date and time components in a local timezone or UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CivilDateTime {
    /// Full Gregorian year (e.g. 2026).
    pub year: i32,
    /// Month in `1..=12`.
    pub month: u8,
    /// Day of month in `1..=31`.
    pub day: u8,
    /// Hour in `0..=23`.
    pub hour: u8,
    /// Minute in `0..=59`.
    pub minute: u8,
    /// Second in `0..=59`.
    pub second: u8,
}

impl CivilDateTime {
    /// Day of week where `0 = Sunday`, `1 = Monday`, ..., `6 = Saturday`.
    pub fn weekday(self) -> u8 {
        weekday_of(self.year, self.month, self.day)
    }

    /// Format canonical minute-precision slot label `YYYY-MM-DDTHH:MM@<tz>`.
    pub fn slot_label(self, tz_name: &str) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}@{tz_name}",
            self.year, self.month, self.day, self.hour, self.minute
        )
    }
}

/// Result of resolving a local wall-clock timestamp into UTC epoch milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LocalResolution {
    /// Unambiguous local wall time.
    Unique {
        /// Resolved UTC epoch milliseconds.
        epoch_ms: i64,
    },
    /// Nonexistent wall time skipped by a DST spring-forward gap.
    SpringGap {
        /// First valid UTC instant immediately after the gap.
        adjusted_epoch_ms: i64,
    },
    /// Ambiguous wall time repeated during a DST fall-back overlap.
    FallOverlap {
        /// Earlier UTC instant (DST offset).
        first_epoch_ms: i64,
        /// Later UTC instant (standard offset).
        second_epoch_ms: i64,
    },
}

impl LocalResolution {
    /// Canonical UTC instant at which a scheduled slot fires once.
    pub const fn fire_epoch_ms(self) -> i64 {
        match self {
            Self::Unique { epoch_ms } => epoch_ms,
            Self::SpringGap { adjusted_epoch_ms } => adjusted_epoch_ms,
            Self::FallOverlap { first_epoch_ms, .. } => first_epoch_ms,
        }
    }
}

/// Parsed timezone definition usable without any filesystem IO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeZoneSpec {
    name: String,
    kind: TzKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TzKind {
    FixedOffset {
        offset_secs: i32,
    },
    PosixRule(PosixTz),
    Tzif {
        transitions: Vec<(i64, i32)>,
        initial_offset: i32,
        footer: Option<PosixTz>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PosixRuleDate {
    month: u8,
    week: u8,
    weekday: u8,
    time_secs: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PosixTz {
    std_offset_secs: i32,
    dst: Option<(i32, PosixRuleDate, PosixRuleDate)>,
}

/// Built-in POSIX TZ strings for common IANA timezones (used when TZif bytes are
/// not supplied or in pure unit tests).
const BUILTIN_ZONES: &[(&str, &str)] = &[
    ("UTC", "UTC0"),
    ("Etc/UTC", "UTC0"),
    ("Etc/GMT", "GMT0"),
    ("Asia/Shanghai", "CST-8"),
    ("Asia/Chongqing", "CST-8"),
    ("Asia/Hong_Kong", "HKT-8"),
    ("Asia/Taipei", "CST-8"),
    ("Asia/Singapore", "SGT-8"),
    ("Asia/Tokyo", "JST-9"),
    ("Asia/Seoul", "KST-9"),
    ("America/New_York", "EST5EDT,M3.2.0,M11.1.0"),
    ("America/Chicago", "CST6CDT,M3.2.0,M11.1.0"),
    ("America/Denver", "MST7MDT,M3.2.0,M11.1.0"),
    ("America/Los_Angeles", "PST8PDT,M3.2.0,M11.1.0"),
    ("America/Phoenix", "MST7"),
    ("Europe/London", "GMT0BST,M3.5.0/1,M10.5.0"),
    ("Europe/Berlin", "CET-1CEST,M3.5.0,M10.5.0/3"),
    ("Europe/Paris", "CET-1CEST,M3.5.0,M10.5.0/3"),
    ("Europe/Zurich", "CET-1CEST,M3.5.0,M10.5.0/3"),
    ("Australia/Sydney", "AEST-10AEDT,M10.1.0,M4.1.0/3"),
];

impl TimeZoneSpec {
    /// Resolve a timezone by IANA name, fixed offset (`+08:00`, `-05:00`), or
    /// optional TZif v2/v3 file bytes.
    pub fn resolve(name: &str, tzif_bytes: Option<&[u8]>) -> Result<Self, String> {
        let trimmed = name.trim();
        validate_timezone_name(trimmed)?;
        if let Some(bytes) = tzif_bytes {
            return Self::from_tzif(trimmed, bytes);
        }
        if let Some(offset_secs) = parse_fixed_offset(trimmed) {
            return Ok(Self {
                name: trimmed.to_string(),
                kind: TzKind::FixedOffset { offset_secs },
            });
        }
        if let Some(&(_, posix)) = BUILTIN_ZONES.iter().find(|&&(k, _)| k == trimmed) {
            let rule = parse_posix_tz(posix)?;
            return Ok(Self {
                name: trimmed.to_string(),
                kind: TzKind::PosixRule(rule),
            });
        }
        Err(format!("unsupported timezone without zoneinfo: {trimmed}"))
    }

    /// Construct a timezone spec from raw TZif v2/v3 bytes.
    pub fn from_tzif(name: &str, bytes: &[u8]) -> Result<Self, String> {
        validate_timezone_name(name)?;
        let ParsedTzif {
            transitions,
            initial_offset,
            footer,
        } = parse_tzif_v2(bytes)?;
        Ok(Self {
            name: name.to_string(),
            kind: TzKind::Tzif {
                transitions,
                initial_offset,
                footer,
            },
        })
    }

    /// Canonical name of this timezone.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// UTC offset in seconds (east-positive) at `utc_secs`.
    pub fn offset_at_utc(&self, utc_secs: i64) -> i32 {
        match &self.kind {
            TzKind::FixedOffset { offset_secs } => *offset_secs,
            TzKind::PosixRule(rule) => rule.offset_at_utc(utc_secs),
            TzKind::Tzif {
                transitions,
                initial_offset,
                footer,
            } => {
                if let Some(&(last_at, last_off)) = transitions.last() {
                    if utc_secs >= last_at {
                        if let Some(posix) = footer {
                            return posix.offset_at_utc(utc_secs);
                        }
                        return last_off;
                    }
                    let idx = transitions.partition_point(|&(t, _)| t <= utc_secs);
                    if idx == 0 {
                        *initial_offset
                    } else {
                        transitions[idx - 1].1
                    }
                } else if let Some(posix) = footer {
                    posix.offset_at_utc(utc_secs)
                } else {
                    *initial_offset
                }
            }
        }
    }

    /// Convert a UTC epoch millisecond timestamp into local civil date/time.
    pub fn utc_ms_to_local(&self, utc_ms: i64) -> CivilDateTime {
        let utc_secs = utc_ms.div_euclid(MS_PER_SEC);
        let offset = i64::from(self.offset_at_utc(utc_secs));
        civil_from_epoch_secs(utc_secs + offset)
    }

    /// Resolve a local wall-clock date/time into UTC epoch milliseconds,
    /// explicitly classifying DST spring-forward gaps and fall-back overlaps.
    pub fn resolve_local(&self, local: CivilDateTime) -> LocalResolution {
        let local_secs = epoch_secs_from_civil(local);
        let probes = [
            self.offset_at_utc(local_secs - 43_200),
            self.offset_at_utc(local_secs),
            self.offset_at_utc(local_secs + 43_200),
        ];
        let mut valid: Vec<i64> = Vec::new();
        for off in probes {
            let cand_utc = local_secs - i64::from(off);
            if self.offset_at_utc(cand_utc) == off && !valid.contains(&cand_utc) {
                valid.push(cand_utc);
            }
        }
        valid.sort_unstable();
        match valid.as_slice() {
            [only] => LocalResolution::Unique {
                epoch_ms: only * MS_PER_SEC,
            },
            [first, second, ..] => LocalResolution::FallOverlap {
                first_epoch_ms: first * MS_PER_SEC,
                second_epoch_ms: second * MS_PER_SEC,
            },
            [] => {
                // Spring-forward gap: find the exact transition instant where local time resumes.
                let mut lo = local_secs - 86_400;
                let mut hi = local_secs + 86_400;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let mid_local = mid + i64::from(self.offset_at_utc(mid));
                    if mid_local < local_secs {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                LocalResolution::SpringGap {
                    adjusted_epoch_ms: lo * MS_PER_SEC,
                }
            }
        }
    }
}

/// Validate a timezone identifier so path traversal and control chars are rejected.
pub fn validate_timezone_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("timezone name must be 1..=64 bytes".to_string());
    }
    if name.starts_with('/') || name.contains("..") || name.contains('\\') {
        return Err(format!("invalid timezone identifier: {name}"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+' | b':'))
    {
        return Err(format!("invalid timezone characters: {name}"));
    }
    Ok(())
}

impl PosixTz {
    fn offset_at_utc(self, utc_secs: i64) -> i32 {
        let Some((dst_offset, start_rule, end_rule)) = self.dst else {
            return self.std_offset_secs;
        };
        let year = civil_from_epoch_secs(utc_secs + i64::from(self.std_offset_secs)).year;
        let start_utc = rule_transition_utc(year, start_rule, self.std_offset_secs);
        let end_utc = rule_transition_utc(year, end_rule, dst_offset);
        let in_dst = if start_utc < end_utc {
            utc_secs >= start_utc && utc_secs < end_utc
        } else {
            utc_secs >= start_utc || utc_secs < end_utc
        };
        if in_dst {
            dst_offset
        } else {
            self.std_offset_secs
        }
    }
}

fn rule_transition_utc(year: i32, rule: PosixRuleDate, prev_offset_secs: i32) -> i64 {
    let dim = days_in_month(year, rule.month);
    let day = if rule.week == 5 {
        let last_dow = weekday_of(year, rule.month, dim);
        let back = u8::try_from((i16::from(last_dow) - i16::from(rule.weekday)).rem_euclid(7))
            .unwrap_or(0);
        dim - back
    } else {
        let first_dow = weekday_of(year, rule.month, 1);
        let offset = u8::try_from((i16::from(rule.weekday) - i16::from(first_dow)).rem_euclid(7))
            .unwrap_or(0);
        1 + offset + (rule.week - 1) * 7
    };
    let midnight_local = days_from_civil(year, rule.month, day) * SECS_PER_DAY;
    midnight_local + i64::from(rule.time_secs) - i64::from(prev_offset_secs)
}

fn parse_fixed_offset(s: &str) -> Option<i32> {
    let sign = match s.as_bytes().first()? {
        b'+' => 1_i32,
        b'-' => -1_i32,
        _ => return None,
    };
    let rest = &s[1..];
    let (h, m) = rest.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let hours: i32 = h.parse().ok()?;
    let mins: i32 = m.parse().ok()?;
    if hours > 14 || mins >= 60 {
        return None;
    }
    Some(sign * (hours * 3600 + mins * 60))
}

fn parse_posix_tz(spec: &str) -> Result<PosixTz, String> {
    let s = spec.trim();
    let (head, rules) = match s.split_once(',') {
        Some((h, r)) => (h, Some(r)),
        None => (s, None),
    };
    let (std_offset_secs, after_std) = parse_posix_offset_after_abbr(head)?;
    let dst_offset_secs = if after_std.is_empty() {
        None
    } else {
        let rest = skip_posix_abbr(after_std);
        if rest.is_empty() {
            Some(std_offset_secs + 3600)
        } else {
            let (off, _) = parse_posix_signed_hms(rest)?;
            Some(-off)
        }
    };
    let dst = match (dst_offset_secs, rules) {
        (Some(dst_off), Some(rule_pair)) => {
            let (start_s, end_s) = rule_pair
                .split_once(',')
                .ok_or_else(|| format!("malformed POSIX DST rule: {spec}"))?;
            let start = parse_posix_m_rule(start_s)?;
            let end = parse_posix_m_rule(end_s)?;
            Some((dst_off, start, end))
        }
        _ => None,
    };
    Ok(PosixTz {
        std_offset_secs,
        dst,
    })
}

fn skip_posix_abbr(s: &str) -> &str {
    if let Some(after_open) = s.strip_prefix('<') {
        after_open.split_once('>').map_or("", |(_, rest)| rest)
    } else {
        s.trim_start_matches(|c: char| c.is_ascii_alphabetic())
    }
}

fn parse_posix_offset_after_abbr(s: &str) -> Result<(i32, &str), String> {
    let rest = skip_posix_abbr(s);
    let (west_secs, tail) = parse_posix_signed_hms(rest)?;
    // POSIX TZ offsets are west-positive; convert to east-positive UTC offset.
    Ok((-west_secs, tail))
}

fn parse_posix_signed_hms(s: &str) -> Result<(i32, &str), String> {
    let (sign, rest) = if let Some(r) = s.strip_prefix('-') {
        (-1_i32, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (1_i32, r)
    } else {
        (1_i32, s)
    };
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == ':'))
        .unwrap_or(rest.len());
    let num = &rest[..end];
    let mut parts = num.split(':');
    let h: i32 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("invalid POSIX offset: {s}"))?;
    let m: i32 = parts
        .next()
        .map(|v| v.parse().map_err(|_| format!("invalid POSIX min: {s}")))
        .transpose()?
        .unwrap_or(0);
    let sec: i32 = parts
        .next()
        .map(|v| v.parse().map_err(|_| format!("invalid POSIX sec: {s}")))
        .transpose()?
        .unwrap_or(0);
    Ok((sign * (h * 3600 + m * 60 + sec), &rest[end..]))
}

fn parse_posix_m_rule(s: &str) -> Result<PosixRuleDate, String> {
    let body = s
        .strip_prefix('M')
        .ok_or_else(|| format!("unsupported POSIX transition rule: {s}"))?;
    let (date_part, time_part) = match body.split_once('/') {
        Some((d, t)) => (d, Some(t)),
        None => (body, None),
    };
    let mut parts = date_part.split('.');
    let month: u8 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("bad month in rule {s}"))?;
    let week: u8 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("bad week in rule {s}"))?;
    let weekday: u8 = parts
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("bad weekday in rule {s}"))?;
    if !(1..=12).contains(&month) || !(1..=5).contains(&week) || weekday > 6 {
        return Err(format!("out-of-range POSIX rule {s}"));
    }
    let time_secs = match time_part {
        Some(tp) => parse_posix_signed_hms(tp)?.0,
        None => 2 * 3600,
    };
    Ok(PosixRuleDate {
        month,
        week,
        weekday,
        time_secs,
    })
}

struct ParsedTzif {
    transitions: Vec<(i64, i32)>,
    initial_offset: i32,
    footer: Option<PosixTz>,
}

fn parse_tzif_v2(bytes: &[u8]) -> Result<ParsedTzif, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
        return Err("invalid TZif magic".to_string());
    }
    let version = bytes[4];
    if !matches!(version, b'2' | b'3' | b'4') {
        return Err(format!("unsupported TZif version byte: {version}"));
    }
    let v1_len = tzif_body_len(&bytes[20..44], 4)?;
    let v2_off = 44 + v1_len;
    if bytes.len() < v2_off + 44 || &bytes[v2_off..v2_off + 4] != b"TZif" {
        return Err("missing TZif v2 header".to_string());
    }
    let hdr = &bytes[v2_off + 20..v2_off + 44];
    let isut = read_be_u32(hdr, 0) as usize;
    let isstd = read_be_u32(hdr, 4) as usize;
    let leap = read_be_u32(hdr, 8) as usize;
    let timecnt = read_be_u32(hdr, 12) as usize;
    let typecnt = read_be_u32(hdr, 16) as usize;
    let charcnt = read_be_u32(hdr, 20) as usize;
    if typecnt == 0 {
        return Err("TZif v2 has zero local time types".to_string());
    }
    let mut pos = v2_off + 44;
    let times_end = pos + timecnt * 8;
    let idx_end = times_end + timecnt;
    let types_end = idx_end + typecnt * 6;
    let body_end = types_end + charcnt + leap * 12 + isstd + isut;
    if bytes.len() < body_end {
        return Err("truncated TZif v2 payload".to_string());
    }
    let mut times = Vec::with_capacity(timecnt);
    for i in 0..timecnt {
        let start = pos + i * 8;
        let t = i64::from_be_bytes(bytes[start..start + 8].try_into().unwrap_or([0; 8]));
        times.push(t);
    }
    pos = times_end;
    let type_indices = &bytes[pos..idx_end];
    pos = idx_end;
    let mut offsets = Vec::with_capacity(typecnt);
    for i in 0..typecnt {
        let start = pos + i * 6;
        let off = i32::from_be_bytes(bytes[start..start + 4].try_into().unwrap_or([0; 4]));
        offsets.push(off);
    }
    let mut transitions = Vec::with_capacity(timecnt);
    for (i, &t) in times.iter().enumerate() {
        let ty = usize::from(type_indices[i]);
        let off = *offsets
            .get(ty)
            .ok_or_else(|| "TZif type index OOB".to_string())?;
        transitions.push((t, off));
    }
    let footer = if body_end < bytes.len() {
        let tail = std::str::from_utf8(&bytes[body_end..]).ok().map(str::trim);
        match tail {
            Some(rule) if !rule.is_empty() => parse_posix_tz(rule).ok(),
            _ => None,
        }
    } else {
        None
    };
    Ok(ParsedTzif {
        transitions,
        initial_offset: offsets[0],
        footer,
    })
}

fn tzif_body_len(hdr: &[u8], time_bytes: usize) -> Result<usize, String> {
    let isut = read_be_u32(hdr, 0) as usize;
    let isstd = read_be_u32(hdr, 4) as usize;
    let leap = read_be_u32(hdr, 8) as usize;
    let timecnt = read_be_u32(hdr, 12) as usize;
    let typecnt = read_be_u32(hdr, 16) as usize;
    let charcnt = read_be_u32(hdr, 20) as usize;
    timecnt
        .checked_mul(time_bytes + 1)
        .and_then(|v| v.checked_add(typecnt * 6))
        .and_then(|v| v.checked_add(charcnt))
        .and_then(|v| v.checked_add(leap * (time_bytes + 4)))
        .and_then(|v| v.checked_add(isstd + isut))
        .ok_or_else(|| "TZif section overflow".to_string())
}

fn read_be_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4]))
}

/// Days since 1970-01-01 (Howard Hinnant's civil calendar algorithm).
pub fn days_from_civil(year: i32, month: u8, day: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Civil `(year, month, day)` from days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i32, u8, u8) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (
        i32::try_from(year).unwrap_or(1970),
        u8::try_from(m).unwrap_or(1),
        u8::try_from(d).unwrap_or(1),
    )
}

/// Convert epoch seconds (already offset to target zone) into `CivilDateTime`.
pub fn civil_from_epoch_secs(secs: i64) -> CivilDateTime {
    let days = secs.div_euclid(SECS_PER_DAY);
    let sod = secs.rem_euclid(SECS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    let hour = u8::try_from(sod / 3600).unwrap_or(0);
    let minute = u8::try_from((sod % 3600) / 60).unwrap_or(0);
    let second = u8::try_from(sod % 60).unwrap_or(0);
    CivilDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
    }
}

/// Convert a `CivilDateTime` to seconds relative to 1970-01-01T00:00:00.
pub fn epoch_secs_from_civil(dt: CivilDateTime) -> i64 {
    days_from_civil(dt.year, dt.month, dt.day) * SECS_PER_DAY
        + i64::from(dt.hour) * 3600
        + i64::from(dt.minute) * 60
        + i64::from(dt.second)
}

/// Convert a UTC civil `(year, month, day, hour, minute)` at second 0 into epoch milliseconds.
pub fn utc_ms(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> i64 {
    epoch_secs_from_civil(CivilDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second: 0,
    }) * MS_PER_SEC
}

/// Days in `(year, month)` accounting for Gregorian leap years.
pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Day of week for `(year, month, day)` where `0 = Sunday`, ..., `6 = Saturday`.
pub fn weekday_of(year: i32, month: u8, day: u8) -> u8 {
    let days = days_from_civil(year, month, day);
    u8::try_from((days + 4).rem_euclid(7)).unwrap_or(0)
}
