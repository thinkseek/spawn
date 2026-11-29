//! `postgres_crash`: the crash lines the database logs append, cleared by a
//! ready line or by silence.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::json;

use super::state::{Event, LogWatch, Monitor};
use super::time::days_from_civil;

/// On start, the last part of a log is read, not all of it.
const LOG_TAIL_BYTES: u64 = 1024 * 1024;

/// The most one reading takes from a log that grew a lot.
const LOG_READ_LIMIT: u64 = 4 * 1024 * 1024;

/// The most lines one crash occurrence quotes.
const CRASH_LINES: usize = 10;

/// A crash line older than this is history, not a reading.
const CRASH_MAX_AGE_MS: i64 = 86_400_000;

/// The line a recovered server writes.
const READY_LINE: &str = "database system is ready to accept connections";

/// The three lines the fleet's monitor called a crash.
const CRASH_PATTERNS: [&str; 3] = ["terminated by signal", "No space left", "could not resize"];

/// The bytes appended to `log`'s file since its last reading, as text, and
/// whether more than one reading takes was left. On start, the last
/// [`LOG_TAIL_BYTES`] only.
fn read_appended(path: &Path, log: &mut LogWatch) -> Result<Option<(String, bool)>, String> {
    let mut file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    if !log.seated {
        log.offset = length.saturating_sub(LOG_TAIL_BYTES);
        log.seated = true;
    }
    if length < log.offset {
        // Rotated or truncated: read the new file from its start.
        log.offset = 0;
        log.carry.clear();
    }
    if length == log.offset {
        return Ok(None);
    }
    let start = length.saturating_sub(LOG_READ_LIMIT).max(log.offset);
    if start > log.offset {
        // Too far behind: skip ahead, and say nothing about what was skipped.
        log.offset = start;
        log.carry.clear();
    }
    file.seek(SeekFrom::Start(log.offset))
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(LOG_READ_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    log.offset = log.offset.saturating_add(bytes.len() as u64);
    let truncated = log.offset < length;
    log.carry.push_str(&String::from_utf8_lossy(&bytes));
    // A line the reading cut waits for its end in the next one.
    let (complete, carry) = match log.carry.rfind('\n') {
        Some(at) => (
            log.carry[..=at].to_string(),
            log.carry[at + 1..].to_string(),
        ),
        None => (String::new(), std::mem::take(&mut log.carry)),
    };
    log.carry = carry;
    Ok(Some((complete, truncated)))
}

/// The stamp and `[pid]` of a crash line stamped within the day, as written,
/// with the stamp's spaces folded out so the key is one word:
/// `2026-11-08T18:25:00.123UTC[1]`. `None` for any other line.
pub(super) fn crash_stamp(line: &str, now: i64) -> Option<(i64, String)> {
    if !CRASH_PATTERNS.iter().any(|pattern| line.contains(pattern)) {
        return None;
    }
    let bytes = line.as_bytes();
    if bytes.len() < 26 {
        return None;
    }
    let date = line.get(0..10)?;
    let time = line.get(11..19)?;
    if date.as_bytes()[4] != b'-'
        || date.as_bytes()[7] != b'-'
        || time.as_bytes()[2] != b':'
        || time.as_bytes()[5] != b':'
        || !date
            .chars()
            .chain(time.chars())
            .all(|c| c.is_ascii_digit() || c == '-' || c == ':')
    {
        return None;
    }
    let year: i64 = date.get(0..4)?.parse().ok()?;
    let month: u32 = date.get(5..7)?.parse().ok()?;
    let day: u32 = date.get(8..10)?.parse().ok()?;
    let hour: i64 = time.get(0..2)?.parse().ok()?;
    let minute: i64 = time.get(3..5)?.parse().ok()?;
    let second: i64 = time.get(6..8)?.parse().ok()?;
    let mut rest = line.get(19..)?;
    let mut millis: i64 = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits: String = fraction.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() != 3 {
            return None;
        }
        millis = digits.parse().ok()?;
        rest = fraction.get(3..)?;
    }
    let rest = rest.strip_prefix(' ')?;
    let (offset_min, rest) = zone(rest)?;
    let rest = rest.strip_prefix(' ')?;
    if !rest.starts_with('[') {
        return None;
    }
    let end = rest.find(']')?;
    if !rest.get(1..end)?.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let written = line.get(..line.len() - rest.len() + end + 1)?;
    // The key is one word: the stamp's spaces are folded out, its text (the
    // date, the time, the zone, the pid) as the line wrote it.
    let prefix = format!(
        "{}T{}",
        written.get(..10)?,
        written.get(11..)?.replace(' ', "")
    );
    let stamp = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    let stamp = stamp * 1000 + millis - i64::from(offset_min) * 60_000;
    (stamp >= now - CRASH_MAX_AGE_MS).then_some((stamp, prefix))
}

/// A postgres log's time zone (`UTC`, `+08`, `-05:30`, `+0800`), as minutes
/// east of UTC, and what follows.
fn zone(text: &str) -> Option<(i32, &str)> {
    if let Some(rest) = text.strip_prefix("UTC") {
        return Some((0, rest));
    }
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = text
        .get(1..)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let (hours, minutes, rest) = match digits.len() {
        2 => (digits.parse::<i32>().ok()?, 0, text.get(3..)?),
        4 => (
            digits.get(..2)?.parse::<i32>().ok()?,
            digits.get(2..4)?.parse::<i32>().ok()?,
            text.get(5..)?,
        ),
        _ => return None,
    };
    let (minutes, rest) = if let Some(rest) = rest.strip_prefix(':') {
        let more: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if more.len() != 2 {
            return None;
        }
        (more.parse::<i32>().ok()?, rest.get(2..)?)
    } else {
        (minutes, rest)
    };
    (hours <= 23 && minutes < 60).then_some((sign * (hours * 60 + minutes), rest))
}

impl Monitor {
    /// A crash line that no ready line followed, and that has been silent
    /// for `SPAWN_ALERT_PG_QUIET_SECS`, clears itself.
    pub(super) fn quiet_crashes(&self, now: i64, out: &mut Vec<Event>) {
        for log in &self.logs {
            let open = self.open_keys("postgres_crash", log.subject);
            let quiet = now.saturating_sub(log.last_match_ms);
            if open.is_empty() || quiet < self.settings.quiet_ms {
                continue;
            }
            for key in open {
                out.push(Event::Clear {
                    key,
                    evidence: json!({
                        "quiet_secs": quiet / 1000, "last_line": log.last_line,
                        "reading_ms": now,
                    }),
                });
            }
        }
    }

    /// Read what the log `index` appended since the last reading.
    pub(super) fn read_log(
        &mut self,
        index: usize,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let subject = self.logs[index].subject;
        let Some(path) = self.logs[index].path.clone() else {
            let message = if subject == "test" {
                "alerts: SPAWN_TEST_DATABASE_LOG names no log: the test database's crash lines are not read"
            } else {
                "alerts: SPAWN_DATABASE_LOG names no log: the live database's crash lines are not read"
            };
            self.say_once(index, message, lines);
            return;
        };
        let read = read_appended(&path, &mut self.logs[index]);
        let (text, truncated) = match read {
            Ok(Some(read)) => read,
            Ok(None) => {
                self.logs[index].said = false;
                return;
            }
            Err(error) => {
                self.say_once(
                    index,
                    &format!("alerts: {}: {error}", path.display()),
                    lines,
                );
                return;
            }
        };
        self.logs[index].said = false;
        self.lines_of_log(index, &path, now, &text, out);
        if truncated {
            lines.push(format!(
                "alerts: {} grew more than the step reads at once; the rest is read next time",
                path.display()
            ));
        }
    }

    /// Say `message` once per log, until it reads again.
    fn say_once(&mut self, index: usize, message: &str, lines: &mut Vec<String>) {
        if !self.logs[index].said {
            self.logs[index].said = true;
            lines.push(message.to_string());
        }
    }

    /// The crash lines of one reading: the occurrences that fire, and the
    /// ready line that clears an open one.
    pub(super) fn lines_of_log(
        &mut self,
        index: usize,
        path: &Path,
        now: i64,
        text: &str,
        out: &mut Vec<Event>,
    ) {
        let subject = self.logs[index].subject;
        let mut matching: Vec<String> = Vec::new();
        for line in text.lines() {
            if let Some((_stamp, prefix)) = crash_stamp(line, now) {
                self.logs[index].last_match_ms = now;
                self.logs[index].last_line = Some(line.to_string());
                if matching.len() < CRASH_LINES && matching.last() != Some(&line.to_string()) {
                    matching.push(line.to_string());
                }
                let key = format!("postgres_crash:{subject}:{prefix}");
                if !self.known.contains_key(&key) {
                    out.push(Event::Fire {
                        key,
                        kind: "postgres_crash",
                        subject: subject.to_string(),
                        evidence: json!({
                            "log": path.display().to_string(),
                            "lines": matching, "reading_ms": now,
                        }),
                        text: format!("the {subject} database's log: {}", line.trim()),
                        notice: false,
                    });
                }
            } else if line.contains(READY_LINE) {
                for key in self.open_keys("postgres_crash", subject) {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "line": line.trim(),
                            "log": path.display().to_string(), "reading_ms": now,
                        }),
                    });
                }
            }
        }
    }
}
