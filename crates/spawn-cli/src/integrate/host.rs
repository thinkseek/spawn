//! Host-fault classification from gate check-tests output and PostgreSQL crash logs.

use std::path::Path;

pub(crate) const CHECK_TESTS_REGRESSION: &str = "regression: check-tests.sh fails on the candidate";
pub(crate) const CHECK_TESTS: &str = "check-tests.sh";
const SECTION: &str = "| == regression: check-tests.sh must still pass";

pub(crate) const CONNECTION_ERRORS: &[&str] = &[
    "error connecting to server",
    "Connection refused",
    "connection closed",
    "server closed the connection unexpectedly",
    "terminating connection because of crash of another server process",
    "the database system is in recovery mode",
    "the database system is starting up",
    "the database system is shutting down",
    "the database system is not yet accepting connections",
    "could not resize shared memory segment",
    "SqlState(E57P0",
    "SqlState(E080",
];
pub(crate) const DATABASE_ERRORS: &[&str] = &["db error", "Error { kind: Db"];
pub(crate) const CRASH_MARKS: &[&str] = &[
    "was terminated by signal",
    "terminating any other active server processes",
    "all server processes terminated; reinitializing",
];
pub(crate) const WINDOW_SLACK_MS: i64 = 1000;
const LOG_TAIL_BYTES: usize = 16 << 20;
const MESSAGE_CHARS: usize = 300;
const CRASH_CHARS: usize = 300;
const CRASH_LINES: usize = 10;
pub(crate) const CHECK_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub(crate) test: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Connection,
    Database,
    Work,
}

impl Class {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Connection => "connection",
            Self::Database => "database",
            Self::Work => "work",
        }
    }
}

pub(crate) fn classify(message: &str) -> Class {
    let lower = message.to_ascii_lowercase();
    let has = |pats: &[&str]| pats.iter().any(|p| lower.contains(&p.to_ascii_lowercase()));
    if has(CONNECTION_ERRORS) {
        Class::Connection
    } else if has(DATABASE_ERRORS) {
        Class::Database
    } else {
        Class::Work
    }
}

fn section(log: &str) -> Vec<&str> {
    let lines: Vec<&str> = log.lines().collect();
    let Some(start) = lines.iter().rposition(|l| l.trim_end() == SECTION) else {
        return Vec::new();
    };
    lines[start + 1..]
        .iter()
        .copied()
        .take_while(|l| !l.starts_with("| == ") && !l.starts_with("| stage gate "))
        .collect()
}

fn body(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('|')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn failed_line(line: &str) -> Option<Failure> {
    let rest = body(line)?.strip_prefix("FAILED ")?;
    let (test, message) = rest
        .split_once(": ")
        .or_else(|| rest.trim_end().strip_suffix(':').map(|t| (t, "")))?;
    let test = test.trim();
    (!test.is_empty() && !test.contains(char::is_whitespace)).then(|| Failure {
        test: test.to_string(),
        message: message.trim_end().to_string(),
    })
}

fn panicked(line: &str) -> Option<&str> {
    let (name, after) = line.strip_prefix("thread '")?.split_once('\'')?;
    let after = after.trim_start();
    let after = match after.strip_prefix('(') {
        Some(id) => id.split_once(')')?.1.trim_start(),
        None => after,
    };
    (!name.is_empty() && after.starts_with("panicked at")).then_some(name)
}

fn ends_message(line: &str) -> bool {
    body(line).is_none_or(|t| {
        t.trim().is_empty()
            || t.starts_with("note:")
            || t.starts_with("---- ")
            || t.starts_with("test result:")
            || t.starts_with("--")
            || panicked(t).is_some()
    })
}

fn excerpt_failures(lines: &[&str]) -> Vec<Failure> {
    let mut failures = Vec::new();
    let mut current: Option<&str> = None;
    let mut at = 0;
    while at < lines.len() {
        let Some(text) = body(lines[at]) else {
            at += 1;
            continue;
        };
        if let Some(test) = text
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
            .filter(|s| !s.is_empty())
        {
            current = Some(test);
            at += 1;
        } else if let Some(test) = panicked(text) {
            at += 1;
            let mut msg = Vec::new();
            while at < lines.len() && !ends_message(lines[at]) {
                msg.push(body(lines[at]).unwrap_or_default().trim_end());
                at += 1;
            }
            if !msg.is_empty() {
                failures.push(Failure {
                    test: test.to_string(),
                    message: msg.join("\n"),
                });
            }
            current = None;
        } else if text.starts_with("Error:") {
            failures.push(Failure {
                test: current.take().unwrap_or("an unnamed test").to_string(),
                message: text.trim_end().to_string(),
            });
            at += 1;
        } else {
            if text.trim_end() == "--" || text.starts_with("test result:") {
                current = None;
            }
            at += 1;
        }
    }
    failures
}

pub(crate) fn check_tests_failures(log: &str) -> Vec<Failure> {
    let lines = section(log);
    let owner: Vec<Failure> = lines.iter().filter_map(|l| failed_line(l)).collect();
    if owner.is_empty() {
        excerpt_failures(&lines)
    } else {
        owner
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checks {
    pub(crate) scenario: String,
    pub(crate) first: String,
    pub(crate) count: usize,
}

fn rejected_stage(line: &str) -> Option<(&str, &str)> {
    let (ms, rest) = line
        .strip_prefix("| stage gate rejected ")?
        .split_once(' ')?;
    ms.strip_suffix("ms")?;
    let (phase, rest) = rest.split_once(": ")?;
    let (scenario, _) = rest.split_once(" must")?;
    let ok = |w: &str| !w.is_empty() && !w.contains(char::is_whitespace);
    (ok(phase) && ok(scenario)).then_some((phase, scenario))
}

pub(crate) fn rejected_checks(log: &str) -> Option<Checks> {
    let lines: Vec<&str> = log.lines().collect();
    let stage = lines.iter().rposition(|l| {
        l.starts_with("| stage gate rejected ") && !l.trim_end().ends_with(" total")
    })?;
    let (phase, scenario) = rejected_stage(lines[stage].trim_end())?;
    let checks: Vec<String> = if scenario == CHECK_TESTS {
        check_tests_failures(log)
            .into_iter()
            .map(|f| f.test)
            .collect()
    } else {
        let header = format!("| == {phase}: {scenario} must");
        let start = lines[..stage]
            .iter()
            .rposition(|l| l.starts_with(&header))?;
        lines[start + 1..stage]
            .iter()
            .take_while(|l| !l.starts_with("| == ") && !l.starts_with("| stage gate "))
            .filter_map(|l| l.strip_prefix("| blackbox: "))
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(ToString::to_string)
            .collect()
    };
    let masked = spawn_core::redact::redact(checks.first()?);
    Some(Checks {
        scenario: scenario.to_string(),
        first: super::cut(&masked, CHECK_CHARS).to_string(),
        count: checks.len(),
    })
}

pub(crate) fn log_time_ms(line: &str) -> Option<i64> {
    let mut words = line.split_whitespace();
    let (date, time, zone) = (words.next()?, words.next()?, words.next()?);
    let zone = match zone {
        "UTC" | "GMT" | "Z" => "Z".to_string(),
        numeric => {
            let (sign, digits) = numeric.split_at_checked(1)?;
            if sign != "+" && sign != "-" {
                return None;
            }
            let digits = digits.replace(':', "");
            if !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            match digits.len() {
                2 => format!("{sign}{digits}:00"),
                4 => format!("{sign}{}:{}", &digits[..2], &digits[2..]),
                _ => return None,
            }
        }
    };
    spawn_core::ingest::utc_ms(&format!("{date}T{time}{zone}"))
}

pub(crate) fn crash_lines(log: &str, started_ms: i64, ended_ms: i64) -> Vec<String> {
    let window =
        started_ms.saturating_sub(WINDOW_SLACK_MS)..=ended_ms.saturating_add(WINDOW_SLACK_MS);
    log.lines()
        .filter(|l| CRASH_MARKS.iter().any(|m| l.contains(m)))
        .filter(|l| log_time_ms(l).is_some_and(|at| window.contains(&at)))
        .take(CRASH_LINES)
        .map(|l| super::cut(l.trim_end(), CRASH_CHARS).to_string())
        .collect()
}

pub(crate) fn read_log(path: &Path) -> std::io::Result<String> {
    super::retained::read_tail(path, LOG_TAIL_BYTES)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostFault {
    pub(crate) failures: Vec<(Failure, Class)>,
    pub(crate) crash: Vec<String>,
}

impl HostFault {
    pub(crate) fn evidence(&self) -> &'static str {
        if self.crash.is_empty() {
            "failures"
        } else {
            "server_log"
        }
    }

    pub(crate) fn failures_value(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.failures
                .iter()
                .map(|(f, c)| {
                    serde_json::json!({
                        "test": f.test,
                        "message": first_line(&f.message),
                        "class": c.name(),
                    })
                })
                .collect(),
        )
    }
}

pub(crate) fn first_line(message: &str) -> String {
    super::cut(
        message.lines().next().unwrap_or_default().trim(),
        MESSAGE_CHARS,
    )
    .to_string()
}

pub(crate) fn host_fault(
    reason: &str,
    log: &str,
    crash: impl FnOnce() -> Vec<String>,
) -> Option<HostFault> {
    if reason.trim() != CHECK_TESTS_REGRESSION {
        return None;
    }
    let failures: Vec<_> = check_tests_failures(log)
        .into_iter()
        .map(|f| {
            let c = classify(&f.message);
            (f, c)
        })
        .collect();
    if failures.is_empty() || failures.iter().any(|(_, c)| *c == Class::Work) {
        return None;
    }
    if failures.iter().all(|(_, c)| *c == Class::Connection) {
        return Some(HostFault {
            failures,
            crash: Vec::new(),
        });
    }
    let crash = crash();
    (!crash.is_empty()).then_some(HostFault { failures, crash })
}
