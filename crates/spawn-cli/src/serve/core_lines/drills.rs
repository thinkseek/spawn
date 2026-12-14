//! Recoverability north star: restore drills and backup age readings.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spawn_core::control::{ControlRecord, ControllersDrillOutcome, DrillOutcome};

use super::Figure;
use crate::serve::lock;

pub(super) const UNIT_LIMIT: Duration = Duration::from_secs(3);
const UNIT_KEPT_MS: i64 = 60_000;
const WEEK_MS: i64 = 7 * 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    Record(String),
    Unit(String),
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Drill {
    pub(super) name: String,
    pub(super) source: Source,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Config {
    pub(super) present: bool,
    pub(super) drills: Vec<Drill>,
    pub(super) status: Option<PathBuf>,
}

pub(super) fn config(text: Option<&str>) -> Config {
    let Some(value) = text.and_then(|t| serde_json::from_str::<Value>(t).ok()) else {
        return Config::default();
    };
    let section = &value["recoverability"];
    if !section.is_object() {
        return Config::default();
    }
    let drills = section["drills"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let name = row["name"].as_str()?.to_string();
            let source = if let Some(record) = row["record"].as_str() {
                Source::Record(record.to_string())
            } else if let Some(unit) = row["unit"].as_str() {
                Source::Unit(unit.to_string())
            } else {
                Source::None
            };
            Some(Drill { name, source })
        })
        .collect();
    let status = section["session_backup_status"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from);
    Config {
        present: true,
        drills,
        status,
    }
}

pub(super) fn unit_allowed(unit: &str) -> bool {
    let Some(stem) = unit.strip_suffix(".service") else {
        return false;
    };
    let mut chars = stem.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Last {
    pub(super) at_ms: Option<i64>,
    pub(super) ok: bool,
    pub(super) reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Reading {
    pub(super) passed_at_ms: Option<i64>,
    pub(super) last: Option<Last>,
}

impl Reading {
    fn counts(&self, since: i64) -> bool {
        self.passed_at_ms.is_some_and(|at| at >= since)
            && self.last.as_ref().is_none_or(|last| last.ok)
    }
}

pub(super) fn parse_show(text: &str) -> Option<i64> {
    parse_last(text)
        .filter(|last| last.ok)
        .and_then(|last| last.at_ms)
}

pub(super) fn parse_last(text: &str) -> Option<Last> {
    let properties: BTreeMap<&str, &str> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let result = *properties.get("Result")?;
    let status = properties.get("ExecMainStatus").copied().unwrap_or("");
    let at_ms = properties
        .get("ExecMainExitTimestamp")
        .and_then(|at| at.trim_start_matches('@').parse::<i64>().ok())
        .filter(|s| *s > 0)
        .map(|s| s.saturating_mul(1000));
    let ok = result == "success" && status == "0";
    if ok && at_ms.is_none() {
        return None;
    }
    Some(Last {
        at_ms,
        ok,
        reason: if ok {
            String::new()
        } else {
            format!("Result={result}, ExecMainStatus={status}")
        },
    })
}

pub(super) fn record_reading(answer: Option<&Value>) -> Reading {
    let Some(answer) = answer else {
        return Reading::default();
    };
    let record = &answer["record"];
    let (ok, reason) = drill_verdict(record).unwrap_or_else(|| {
        (
            record["ok"] == Value::Bool(true),
            record["reason"].as_str().unwrap_or("").to_string(),
        )
    });
    Reading {
        passed_at_ms: answer["passed_at_ms"].as_i64(),
        last: Some(Last {
            at_ms: answer["at_ms"].as_i64(),
            ok,
            reason,
        }),
    }
}

fn drill_verdict(record: &Value) -> Option<(bool, String)> {
    if !record["type"].as_str()?.starts_with("backup.drilled.") {
        return None;
    }
    let unwritten = |why: &dyn std::fmt::Display| {
        (false, format!("not a drill record any writer wrote: {why}"))
    };
    let verdict = |outcome: Result<DrillOutcome<'_>, _>| match outcome {
        Ok(DrillOutcome::Passed) => (true, String::new()),
        Ok(DrillOutcome::Failed { reason }) => (false, reason.to_string()),
        Err(error) => unwritten(&error),
    };
    Some(match ControlRecord::from_value_strict(record) {
        Ok(
            ControlRecord::BackupDrilledTranscripts(drill)
            | ControlRecord::BackupDrilledMissions(drill)
            | ControlRecord::BackupDrilledSync(drill),
        ) => verdict(drill.outcome()),
        Ok(ControlRecord::BackupDrilledControllers(drill)) => {
            verdict(drill.outcome().map(|outcome| match outcome {
                ControllersDrillOutcome::Compared { outcome, .. } => outcome,
                ControllersDrillOutcome::Unrestorable { reason } => DrillOutcome::Failed { reason },
            }))
        }
        Ok(other) => unwritten(&other.kind().as_str()),
        Err(error) => unwritten(&error),
    })
}

pub(super) fn show(
    program: &str,
    unit: &str,
    user: bool,
    limit: Duration,
) -> Result<String, String> {
    use std::os::unix::process::CommandExt as _;

    if !unit_allowed(unit) {
        return Err(format!("unit {unit:?} refused"));
    }
    let mut child = Command::new(program)
        .args(user.then_some("--user"))
        .args([
            "show",
            "-p",
            "LoadState,Result,ExecMainStatus,ExecMainExitTimestamp",
            "--timestamp=unix",
            "--",
            unit,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("{program}: {error}"))?;
    let mut stdout = child.stdout.take();
    let (send, output) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(stdout) = stdout.as_mut() {
            let _ = stdout.read_to_string(&mut text);
        }
        let _ = send.send(text);
    });
    let group = child.id();
    let kill_group = || {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{group}")])
            .stderr(Stdio::null())
            .status();
    };
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                kill_group();
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ran over {} ms", limit.as_millis()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.to_string()),
        }
    };
    let Ok(text) = output.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
        kill_group();
        return Err(format!(
            "its output did not end within {} ms (a process it started holds it)",
            limit.as_millis()
        ));
    };
    let _ = reader.join();
    if status.success() {
        Ok(text)
    } else {
        Err(format!("exited {status}"))
    }
}

static UNITS: Mutex<BTreeMap<String, (i64, Reading)>> = Mutex::new(BTreeMap::new());
static SHOWING: Mutex<()> = Mutex::new(());
static USER_UNITS: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());
static REFUSED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn unit_reading(unit: &str, now_ms: i64) -> Reading {
    if !unit_allowed(unit) {
        if lock(&REFUSED).insert(unit.to_string()) {
            eprintln!(
                "core-lines: drill unit {unit:?} refused: not [A-Za-z0-9][A-Za-z0-9@._-]*.service"
            );
        }
        return Reading::default();
    }
    let _showing = lock(&SHOWING);
    if let Some((at, reading)) = lock(&UNITS).get(unit).cloned()
        && now_ms.saturating_sub(at) < UNIT_KEPT_MS
    {
        return reading;
    }
    let program = crate::env_value("SPAWN_SYSTEMCTL").unwrap_or_else(|| "systemctl".to_string());
    let reading = read_unit(&program, unit, UNIT_LIMIT);
    lock(&UNITS).insert(unit.to_string(), (now_ms, reading.clone()));
    reading
}

pub(super) fn not_found(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim_end() == "LoadState=not-found")
}

fn show_timed(
    program: &str,
    unit: &str,
    user: bool,
    limit: Duration,
) -> (Result<String, String>, u128) {
    let started = Instant::now();
    (
        show(program, unit, user, limit),
        started.elapsed().as_millis(),
    )
}

fn read_unit(program: &str, unit: &str, limit: Duration) -> Reading {
    let key = (program.to_string(), unit.to_string());
    let run = |user: bool| {
        let flag = if user { " --user" } else { "" };
        let (res, took) = show_timed(program, unit, user, limit);
        match res {
            Ok(text) => Some((text, took, flag)),
            Err(why) => {
                eprintln!("core-lines: {program}{flag} show {unit}: {why} ({took} ms)");
                None
            }
        }
    };
    let first_user = lock(&USER_UNITS).contains(&key);
    let Some((text, took, flag)) = run(first_user) else {
        return Reading::default();
    };
    if !not_found(&text) {
        eprintln!("core-lines: {program}{flag} show {unit}: {took} ms");
        return unit_of(&text);
    }
    let msg = if first_user {
        lock(&USER_UNITS).remove(&key);
        "no longer a user unit ({took} ms); asking the system manager"
    } else {
        "not a system unit ({took} ms); asking the user manager"
    };
    eprintln!(
        "core-lines: {program}{flag} show {unit}: {}",
        msg.replace("{took}", &took.to_string())
    );
    let Some((text, took, flag)) = run(!first_user) else {
        return Reading::default();
    };
    eprintln!("core-lines: {program}{flag} show {unit}: {took} ms");
    if !first_user && !not_found(&text) {
        lock(&USER_UNITS).insert(key);
    }
    unit_of(&text)
}

fn unit_of(text: &str) -> Reading {
    Reading {
        passed_at_ms: parse_show(text),
        last: parse_last(text),
    }
}

pub(super) fn readings(
    config: &Config,
    mut record: impl FnMut(&str) -> Reading,
    mut unit: impl FnMut(&str) -> Reading,
) -> Vec<Reading> {
    let mut types: BTreeMap<&str, Reading> = BTreeMap::new();
    config
        .drills
        .iter()
        .map(|drill| match &drill.source {
            Source::Record(kind) => types
                .entry(kind.as_str())
                .or_insert_with(|| record(kind))
                .clone(),
            Source::Unit(name) if unit_allowed(name) => unit(name),
            Source::Unit(_) | Source::None => Reading::default(),
        })
        .collect()
}

pub(super) fn drills_json(config: &Config, readings: &[Reading]) -> Value {
    json!(
        config
            .drills
            .iter()
            .zip(readings)
            .map(|(drill, reading)| {
                let source = match &drill.source {
                    Source::Record(kind) => json!(format!("record {kind}")),
                    Source::Unit(unit) => json!(format!("unit {unit}")),
                    Source::None => Value::Null,
                };
                let last = reading.last.as_ref().map_or(
                    Value::Null,
                    |last| json!({"at_ms": last.at_ms, "ok": last.ok, "reason": last.reason}),
                );
                json!({
                    "name": drill.name,
                    "source": source,
                    "passed_at_ms": reading.passed_at_ms,
                    "last": last,
                })
            })
            .collect::<Vec<_>>()
    )
}

pub(super) fn status_at_ms(path: Option<&Path>) -> Option<i64> {
    let text = std::fs::read_to_string(path?).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    Some(value["at"].as_i64()?.saturating_mul(1000))
}

pub(super) fn figures(
    readings: &[Reading],
    status_at_ms: Option<i64>,
    now_ms: i64,
) -> (Figure, Vec<Figure>) {
    let age =
        |at: Option<i64>| at.map_or(Value::Null, |at| json!(now_ms.saturating_sub(at).max(0)));
    let since = now_ms.saturating_sub(WEEK_MS);
    let within = if readings.is_empty() {
        Value::Null
    } else {
        json!(readings.iter().filter(|r| r.counts(since)).count())
    };
    (
        Figure::new(
            "recoverability.restores_passed",
            "Critical resources with a restore passed in 7 days",
            "count",
            within,
        ),
        vec![
            Figure::new(
                "recoverability.session_backup_age",
                "Age of the newest session backup",
                "ms",
                age(status_at_ms),
            ),
            Figure::new(
                "recoverability.oldest_drill_age",
                "Age of the oldest passed drill",
                "ms",
                age(readings.iter().filter_map(|r| r.passed_at_ms).min()),
            ),
        ],
    )
}

pub(super) fn out_of_rows(star: &mut Figure, config: &Config) {
    if config.drills.is_empty() {
        return;
    }
    star.of = Some(config.drills.len());
    star.note = Some(format!(
        "rows: {}",
        config
            .drills
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    ));
}

pub(super) struct Drills {
    pub(super) north_star: Figure,
    pub(super) guardrails: Vec<Figure>,
    pub(super) list: Value,
}

pub(super) fn read(
    store: &spawn_postgres::PostgresStore,
    text: Option<&str>,
    now_ms: i64,
) -> Drills {
    let config = config(text);
    let readings = readings(
        &config,
        |kind| match store.drill_of_type(kind) {
            Ok(answer) => record_reading(answer.as_ref()),
            Err(error) => {
                eprintln!("core-lines: the newest {kind}: {error}");
                Reading::default()
            }
        },
        |unit| unit_reading(unit, now_ms),
    );
    for drill in &config.drills {
        if let Source::Unit(unit) = &drill.source
            && !unit_allowed(unit)
        {
            unit_reading(unit, now_ms);
        }
    }
    let (mut north_star, mut guardrails) =
        figures(&readings, status_at_ms(config.status.as_deref()), now_ms);
    out_of_rows(&mut north_star, &config);
    if !config.present {
        guardrails.clear();
    }
    Drills {
        north_star,
        guardrails,
        list: drills_json(&config, &readings),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, Drill, Last, Reading, Source, drills_json, parse_last, parse_show, record_reading,
        status_at_ms, unit_allowed,
    };
    use serde_json::json;

    #[test]
    fn drills_parsing_unit_allowlist_and_status_matrix() {
        assert!(unit_allowed("spawn-restore-drill.service"));
        assert!(!unit_allowed("../evil.service"));
        assert!(!unit_allowed(""));
        assert!(
            parse_show("Result=success\nExecMainStatus=0\nExecMainExitTimestamp=@1700000000\n")
                .is_some()
        );
        assert!(
            parse_last("Result=success\nExecMainStatus=0\nExecMainExitTimestamp=@1700000000\n")
                .is_some()
        );

        let cfg = Config {
            present: true,
            drills: vec![Drill {
                name: "restore".into(),
                source: Source::Record("restore".into()),
            }],
            status: None,
        };
        let r = Reading {
            passed_at_ms: Some(1_000),
            last: Some(Last {
                at_ms: Some(1_000),
                ok: true,
                reason: String::new(),
            }),
        };
        let rec = record_reading(Some(
            &json!({"passed_at_ms": 1_000, "at_ms": 1_000, "record": {"ok": true}}),
        ));
        assert_eq!(rec.passed_at_ms, Some(1_000));
        let out = drills_json(&cfg, &[r]);
        assert_eq!(out.as_array().unwrap().len(), 1);
        assert_eq!(status_at_ms(None), None);
    }
}
