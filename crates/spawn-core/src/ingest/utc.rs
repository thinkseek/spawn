//! Times an engine writes, read as milliseconds since the epoch
//! ([`utc_ms`]).

/// A time with a `+HH:MM`/`-HH:MM` zone: the time without it, and the
/// zone's offset from UTC in milliseconds.
fn numeric_zone(text: &str) -> Option<(&str, i64)> {
    let split = text.len().checked_sub(6)?;
    let (text, zone) = (text.get(..split)?, text.get(split..)?);
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, minutes) = zone.get(1..)?.split_once(':')?;
    let (hours, minutes) = (hours.parse::<i64>().ok()?, minutes.parse::<i64>().ok()?);
    if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
        return None;
    }
    Some((text, sign * (hours * 60 + minutes) * 60_000))
}

/// Milliseconds since the epoch of an RFC 3339 time such as
/// `2026-11-04T05:46:12.345Z` (the form Claude Code writes) or one with a
/// numeric offset, `2026-11-04T13:46:12.345+08:00`.
///
/// Total: any text that is not such a time, a field out of its range
/// (years 1 to 9999), gives `None`, never a panic or a wrapped value; the
/// text may come from a file an engine writes.
pub fn utc_ms(text: &str) -> Option<i64> {
    let (text, offset_ms) = match text.strip_suffix('Z') {
        Some(text) => (text, 0),
        None => numeric_zone(text)?,
    };
    let (date, time) = text.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut clock = clock.splitn(3, ':').map(str::parse::<i64>);
    let (hour, minute, second) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    let millis: i64 = format!("{fraction:0<3}").get(..3)?.parse().ok()?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis - offset_ms)
}
