//! RFC 3339 timestamps, span durations, and UTC day slicing.

pub(crate) const DAY_MS: i64 = 86_400_000;
pub(crate) const HOUR_MS: i64 = 3_600_000;

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn digits(text: &str, width: usize) -> Option<(i64, &str)> {
    let head = text.get(..width)?;
    head.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| head.parse().ok())
        .flatten()
        .map(|n| (n, &text[width..]))
}

pub(crate) fn parse_rfc3339(text: &str) -> Option<i64> {
    let (yr, rest) = digits(text, 4)?;
    let (mo, rest) = digits(rest.strip_prefix('-')?, 2)?;
    let (day, rest) = digits(rest.strip_prefix('-')?, 2)?;
    if !(1..=12).contains(&mo) || day < 1 || day > days_in_month(yr, mo) {
        return None;
    }
    let date_ms = days_from_civil(yr, mo, day) * DAY_MS;
    if rest.is_empty() {
        return Some(date_ms);
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let (hr, rest) = digits(rest, 2)?;
    let (mi, rest) = digits(rest.strip_prefix(':')?, 2)?;
    let (sec, mut rest) = digits(rest.strip_prefix(':')?, 2)?;
    if hr > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut millis = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let len = frac.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        let mut scale = 100;
        for b in frac.bytes().take(len.min(3)) {
            millis += i64::from(b - b'0') * scale;
            scale /= 10;
        }
        rest = &frac[len..];
    }
    let off = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (oh, tail) = digits(&rest[1..], 2)?;
            let (om, tail) = digits(tail.strip_prefix(':')?, 2)?;
            if !tail.is_empty() || oh > 23 || om > 59 {
                return None;
            }
            sign * (oh * 60 + om)
        }
    };
    Some(date_ms + ((hr * 60 + mi - off) * 60 + sec.min(59)) * 1000 + millis)
}

pub(crate) fn parse_span(text: &str) -> Option<i64> {
    let unit = text.chars().last()?;
    let num = &text[..text.len() - unit.len_utf8()];
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count: i64 = num.parse().ok().filter(|&c| c > 0)?;
    let unit_ms = match unit {
        's' => 1000,
        'm' => 60_000,
        'h' => HOUR_MS,
        'd' => DAY_MS,
        'w' => 7 * DAY_MS,
        _ => return None,
    };
    count.checked_mul(unit_ms)
}

pub(crate) fn format_rfc3339(ms: i64) -> String {
    let (yr, mo, day) = civil_from_days(ms.div_euclid(DAY_MS));
    let tod = ms.rem_euclid(DAY_MS);
    let (hr, mi, sec, frac) = (
        tod / HOUR_MS,
        tod / 60_000 % 60,
        tod / 1000 % 60,
        tod % 1000,
    );
    if frac == 0 {
        format!("{yr:04}-{mo:02}-{day:02}T{hr:02}:{mi:02}:{sec:02}Z")
    } else {
        format!("{yr:04}-{mo:02}-{day:02}T{hr:02}:{mi:02}:{sec:02}.{frac:03}Z")
    }
}

pub(crate) fn day_of(ms: i64) -> String {
    let (y, mo, d) = civil_from_days(ms.div_euclid(DAY_MS));
    format!("{y:04}-{mo:02}-{d:02}")
}

pub(crate) fn days(since: i64, until: i64) -> Vec<(String, i64, i64)> {
    let mut out = Vec::new();
    let mut start = since;
    while start < until {
        let end = ((start.div_euclid(DAY_MS) + 1) * DAY_MS).min(until);
        out.push((day_of(start), start, end));
        start = end;
    }
    out
}
