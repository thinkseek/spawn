//! Storage and database alert rules (`archive_failed`, `database_size`, `postgres_crash`).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, LogWatch, Monitor};
use super::util::{days_from_civil, scrub, time_text};

pub(super) const KIND: &str = "archive_failed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Occurrence {
    pub(super) key: String,
    pub(super) reason: String,
}

impl Monitor {
    pub(super) fn read_archives(
        &mut self,
        store: &spawn_postgres::PostgresStore,
        now: i64,
        moved: bool,
        lines: &mut Vec<String>,
    ) {
        if !moved && !self.archives_due {
            return;
        }
        let read = store
            .alert_archives(self.archives_after)
            .map_err(|e| e.to_string());
        self.archives_read(read, lines, |monitor, events, lines| {
            monitor.flush(store, now, &events, lines);
        });
    }

    pub(super) fn archives_read(
        &mut self,
        read: Result<Value, String>,
        lines: &mut Vec<String>,
        mut record: impl FnMut(&mut Self, Vec<Event>, &mut Vec<String>),
    ) {
        let rows = match read {
            Ok(rows) => rows,
            Err(error) => {
                lines.push(format!(
                    "alerts: read the transcript archive's events: {error}"
                ));
                self.archives_due = true;
                return;
            }
        };
        self.archives_due = false;
        for row in rows.as_array().into_iter().flatten() {
            let mut out = Vec::new();
            self.archive_event(row, &mut out);
            if let Some(id) = row["event_id"].as_i64() {
                self.archives_after = id;
            }
            if !out.is_empty() {
                record(self, out, lines);
            }
        }
    }

    fn archive_event(&mut self, row: &Value, out: &mut Vec<Event>) {
        let (Some(id), Some(agent), Some(native)) = (
            row["event_id"].as_i64(),
            row["agent_id"].as_str(),
            row["native"].as_str(),
        ) else {
            return;
        };
        let transcript = (agent.to_string(), native.to_string());
        let session = row["session_id"].as_str().unwrap_or_default();
        match row["name"].as_str().unwrap_or_default() {
            "archive.failed" => {
                let reason = scrub(row["reason"].as_str().unwrap_or_default());
                if let Some(occ) = self.archive_occurrences.get_mut(&transcript) {
                    occ.reason = reason;
                    return;
                }
                let key = format!("{KIND}:{agent}:{native}:{id}");
                let since = row["at_ms"].as_i64().unwrap_or_default();
                out.push(Event::fire(
                    key.clone(),
                    KIND,
                    agent,
                    json!({
                        "agent_id": agent, "session_id": session, "native": native,
                        "reason": reason, "since_ms": since, "event_id": id,
                    }),
                    format!(
                        "the transcript archive of {agent} (session {session}, native session \
                         {native}) copies nothing: {reason}; unarchived since {} UTC; at risk \
                         from Claude Code's cleanup",
                        time_text(since)
                    ),
                ));
                self.archive_occurrences
                    .insert(transcript, Occurrence { key, reason });
            }
            "archive.resumed" => {
                self.archive_occurrences.remove(&transcript);
                Self::clear_keys(
                    self.open_archive_alerts(agent, native, id),
                    &json!({
                        "agent_id": agent, "session_id": session,
                        "native": native, "event_id": id,
                    }),
                    out,
                );
            }
            _ => {}
        }
    }

    fn open_archive_alerts(&self, agent: &str, native: &str, before: i64) -> Vec<String> {
        self.known
            .iter()
            .filter(|(_, r)| {
                r.open()
                    && r.kind == KIND
                    && r.evidence["agent_id"].as_str() == Some(agent)
                    && r.evidence["native"].as_str() == Some(native)
                    && r.evidence["event_id"].as_i64().is_some_and(|f| f < before)
            })
            .map(|(k, _)| k.clone())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DatabaseSize {
    role: &'static str,
    name: String,
    bytes: u64,
    schemas: u64,
}

impl DatabaseSize {
    fn from_value(role: &'static str, value: &Value) -> Option<Self> {
        Some(Self {
            role,
            name: value["name"].as_str()?.to_string(),
            bytes: value["bytes"].as_u64()?,
            schemas: value["schemas"].as_u64()?,
        })
    }
}

pub(super) fn ratio_of(bytes: u64, log_bytes: u64) -> Option<f64> {
    if log_bytes == 0 {
        return None;
    }
    let (bytes, log) = (u128::from(bytes), u128::from(log_bytes));
    let tenths = (bytes * 20 + log) / (2 * log);
    format!("{}.{}", tenths / 10, tenths % 10).parse().ok()
}

pub(super) fn size_text(bytes: u64) -> String {
    const MIB: u128 = 1024 * 1024;
    let bytes = u128::from(bytes);
    let (unit, scale) = if bytes < 1024 * MIB {
        ("MB", MIB)
    } else {
        ("GB", 1024 * MIB)
    };
    let tenths = (bytes * 20 + scale) / (2 * scale);
    format!("{}.{} {unit}", tenths / 10, tenths % 10)
}

impl Monitor {
    pub(super) fn read_databases(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let live = store.database_size().map_err(|e| e.to_string());
        let passfile = crate::config::pg_passfile();
        let tests: Vec<(&'static str, Result<Value, String>)> = self
            .settings
            .test_databases
            .iter()
            .map(|(role, url)| {
                (
                    *role,
                    spawn_postgres::test_database_size_with_passfile(&url.0, passfile.as_deref())
                        .map_err(|e| e.to_string()),
                )
            })
            .collect();
        self.database_events(now, live, &tests, out, lines);
    }

    pub(super) fn database_events(
        &self,
        now: i64,
        live: Result<Value, String>,
        tests: &[(&'static str, Result<Value, String>)],
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let live = match live {
            Ok(live) => live,
            Err(error) => {
                lines.push(format!(
                    "alerts: the live database's size: {}",
                    scrub(&error)
                ));
                return;
            }
        };
        let Some(log_bytes) = live["log_bytes"].as_u64() else {
            lines.push("alerts: the live database's size: no event log bytes".to_string());
            return;
        };
        let mut readings: Vec<DatabaseSize> = Vec::new();
        let mut read = |role: &'static str, value: &Value, lines: &mut Vec<String>| {
            match DatabaseSize::from_value(role, value) {
                Some(r) if readings.iter().all(|seen| seen.name != r.name) => readings.push(r),
                Some(_) => {}
                None => lines.push(format!("alerts: the {role} database's size: unreadable")),
            }
        };
        read("live", &live, lines);
        for (role, reading) in tests {
            match reading {
                Ok(v) => read(role, v, lines),
                Err(error) => lines.push(format!(
                    "alerts: the {role} database's size: {}",
                    scrub(error)
                )),
            }
        }
        let floor = u128::from(self.settings.database_floor_mb) * 1024 * 1024;
        let ratio = u128::from(self.settings.database_ratio);
        for r in readings {
            let subject = format!("database {}", r.name);
            let bytes = u128::from(r.bytes);
            let evidence = json!({
                "database": r.name, "role": r.role, "bytes": r.bytes, "log_bytes": log_bytes,
                "ratio": ratio_of(r.bytes, log_bytes), "schemas": r.schemas,
                "floor_mb": self.settings.database_floor_mb,
                "max_ratio": self.settings.database_ratio, "reading_ms": now,
            });
            let open = self.open_keys("database_size", &subject);
            if bytes >= floor && bytes > ratio * u128::from(log_bytes) {
                if open.is_empty() {
                    let against = ratio_of(r.bytes, log_bytes).map_or_else(
                        || "and the live event log is empty".to_string(),
                        |ratio| {
                            format!(
                                "{ratio} times its live event log of {}",
                                size_text(log_bytes)
                            )
                        },
                    );
                    out.push(Event::fire(
                        format!("database_size:{}:{now}", r.name),
                        "database_size",
                        subject,
                        evidence,
                        format!(
                            "database {} ({}) holds {}, {against}: {} schemas",
                            r.name,
                            r.role,
                            size_text(r.bytes),
                            r.schemas
                        ),
                    ));
                }
            } else {
                Self::clear_keys(open, &evidence, out);
            }
        }
    }
}

const LOG_TAIL_BYTES: u64 = 1024 * 1024;
const LOG_READ_LIMIT: u64 = 4 * 1024 * 1024;
const CRASH_LINES: usize = 10;
const CRASH_MAX_AGE_MS: i64 = 86_400_000;
const READY_LINE: &str = "database system is ready to accept connections";
const CRASH_PATTERNS: [&str; 3] = ["terminated by signal", "No space left", "could not resize"];

fn read_appended(path: &Path, log: &mut LogWatch) -> Result<Option<(String, bool)>, String> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let length = file.metadata().map_err(|e| e.to_string())?.len();
    if !log.seated {
        log.offset = length.saturating_sub(LOG_TAIL_BYTES);
        log.seated = true;
    }
    if length < log.offset {
        log.offset = 0;
        log.carry.clear();
    }
    if length == log.offset {
        return Ok(None);
    }
    let start = length.saturating_sub(LOG_READ_LIMIT).max(log.offset);
    if start > log.offset {
        log.offset = start;
        log.carry.clear();
    }
    file.seek(SeekFrom::Start(log.offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.take(LOG_READ_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    log.offset = log.offset.saturating_add(bytes.len() as u64);
    let truncated = log.offset < length;
    log.carry.push_str(&String::from_utf8_lossy(&bytes));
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

pub(super) fn crash_stamp(line: &str, now: i64) -> Option<(i64, String)> {
    if !CRASH_PATTERNS.iter().any(|p| line.contains(p)) || line.len() < 26 {
        return None;
    }
    let (date, time) = (line.get(0..10)?, line.get(11..19)?);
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
    let (year, month, day): (i64, u32, u32) = (
        date.get(0..4)?.parse().ok()?,
        date.get(5..7)?.parse().ok()?,
        date.get(8..10)?.parse().ok()?,
    );
    let (hour, minute, second): (i64, i64, i64) = (
        time.get(0..2)?.parse().ok()?,
        time.get(3..5)?.parse().ok()?,
        time.get(6..8)?.parse().ok()?,
    );
    let (mut rest, mut millis) = (line.get(19..)?, 0i64);
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits: String = fraction.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() != 3 {
            return None;
        }
        millis = digits.parse().ok()?;
        rest = fraction.get(3..)?;
    }
    let (offset_min, rest) = zone(rest.strip_prefix(' ')?)?;
    let rest = rest.strip_prefix(' ')?;
    let end = rest.strip_prefix('[')?.find(']')?;
    if !rest.get(1..=end)?.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let written = line.get(..line.len() - rest.len() + end + 2)?;
    let prefix = format!(
        "{}T{}",
        written.get(..10)?,
        written.get(11..)?.replace(' ', "")
    );
    let stamp = days_from_civil(year, month, day)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        * 1000
        + millis
        - i64::from(offset_min) * 60_000;
    (stamp >= now - CRASH_MAX_AGE_MS).then_some((stamp, prefix))
}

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
    pub(super) fn quiet_crashes(&self, now: i64, out: &mut Vec<Event>) {
        for log in &self.logs {
            let open = self.open_keys("postgres_crash", log.subject);
            let quiet = now.saturating_sub(log.last_match_ms);
            if !open.is_empty() && quiet >= self.settings.quiet_ms {
                Self::clear_keys(
                    open,
                    &json!({
                        "quiet_secs": quiet / 1000, "last_line": log.last_line, "reading_ms": now,
                    }),
                    out,
                );
            }
        }
    }

    pub(super) fn read_log(
        &mut self,
        index: usize,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let subject = self.logs[index].subject;
        let Some(path) = self.logs[index].path.clone() else {
            let msg = if subject == "test" {
                "alerts: SPAWN_TEST_DATABASE_LOG names no log: the test database's crash lines are not read"
            } else {
                "alerts: SPAWN_DATABASE_LOG names no log: the live database's crash lines are not read"
            };
            self.say_once(index, msg, lines);
            return;
        };
        let (text, truncated) = match read_appended(&path, &mut self.logs[index]) {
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

    fn say_once(&mut self, index: usize, message: &str, lines: &mut Vec<String>) {
        if !self.logs[index].said {
            self.logs[index].said = true;
            lines.push(message.to_string());
        }
    }

    pub(super) fn lines_of_log(
        &mut self,
        index: usize,
        path: &Path,
        now: i64,
        text: &str,
        out: &mut Vec<Event>,
    ) {
        let subject = self.logs[index].subject;
        let log_path = path.display().to_string();
        let mut matching: Vec<String> = Vec::new();
        for line in text.lines() {
            if let Some((_, prefix)) = crash_stamp(line, now) {
                self.logs[index].last_match_ms = now;
                self.logs[index].last_line = Some(line.to_string());
                if matching.len() < CRASH_LINES && matching.last().map(String::as_str) != Some(line)
                {
                    matching.push(line.to_string());
                }
                let key = format!("postgres_crash:{subject}:{prefix}");
                if !self.known.contains_key(&key) {
                    out.push(Event::fire(
                        key,
                        "postgres_crash",
                        subject,
                        json!({"log": log_path, "lines": matching, "reading_ms": now}),
                        format!("the {subject} database's log: {}", line.trim()),
                    ));
                }
            } else if line.contains(READY_LINE) {
                self.clear_open(
                    "postgres_crash",
                    subject,
                    &json!({"line": line.trim(), "log": log_path, "reading_ms": now}),
                    out,
                );
            }
        }
    }
}
