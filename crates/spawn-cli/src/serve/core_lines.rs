//! `GET /api/core-lines`: north stars, guardrails, ranges, trends, and diagnostics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};

mod disk;
mod drills;
pub(crate) mod kept;
mod observability;
mod performance;
mod quiet;
mod recoverability;
mod schemas;
mod scratch;
mod storage;
mod trends;
mod unowned;

use observability::{Observed, count_not_measured, observability_line};
use performance::{measured_samples, performance_line, performance_now};
use quiet::{samples_since, zero_for_a_week};
use recoverability::{nightly_facts, recoverability};
use storage::storage_line;
use trends::trends;

const RANGES_FILE: &str = "core-lines.json";
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FreshnessState {
    Fresh {},
    Stale {},
    NotMeasuredYet {},
}

impl Default for FreshnessState {
    fn default() -> Self {
        Self::Fresh {}
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(super) struct Figure {
    pub(super) key: &'static str,
    pub(super) name: &'static str,
    pub(super) unit: &'static str,
    pub(super) value: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub(super) measuring_since_ms: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) window: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) as_of_ms: Option<i64>,
    #[serde(skip)]
    pub(super) freshness: FreshnessState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) judged: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by_mission: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by_source: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) by_owner: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) of: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) range_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) basis: Option<String>,
}

impl Figure {
    fn new(key: &'static str, name: &'static str, unit: &'static str, value: Value) -> Self {
        Self {
            key,
            name,
            unit,
            value,
            ..Self::default()
        }
    }

    fn not_measured_yet(key: &'static str, name: &'static str, unit: &'static str) -> Self {
        Self {
            freshness: FreshnessState::NotMeasuredYet {},
            ..Self::new(key, name, unit, Value::Null)
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Line {
    pub(super) name: &'static str,
    pub(super) north_star: Figure,
    pub(super) guardrails: Vec<Figure>,
}

impl Line {
    pub(super) fn figures(&self) -> impl Iterator<Item = &Figure> {
        std::iter::once(&self.north_star).chain(&self.guardrails)
    }

    pub(super) fn figures_mut(&mut self) -> impl Iterator<Item = &mut Figure> {
        std::iter::once(&mut self.north_star).chain(&mut self.guardrails)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Range {
    min: Option<f64>,
    max: Option<f64>,
}

impl Range {
    fn json(self) -> Value {
        let mut object = Map::new();
        if let Some(min) = self.min {
            object.insert("min".into(), number(min));
        }
        if let Some(max) = self.max {
            object.insert("max".into(), number(max));
        }
        Value::Object(object)
    }

    fn holds(self, value: f64) -> bool {
        self.min.is_none_or(|min| value >= min) && self.max.is_none_or(|max| value <= max)
    }
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        #[allow(clippy::cast_possible_truncation)]
        let whole = value as i64;
        json!(whole)
    } else {
        json!(value)
    }
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Ranges {
    pub(super) bounds: BTreeMap<String, Range>,
    pub(super) targets: BTreeMap<String, f64>,
    pub(super) ignored: Vec<(String, &'static str)>,
    pub(super) error: Option<String>,
}

pub(super) fn parse_ranges(text: Option<&str>, known: &[&str]) -> Ranges {
    let Some(text) = text else {
        return Ranges::default();
    };
    let failed = |error: String| Ranges {
        error: Some(error),
        ..Ranges::default()
    };
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(error) => return failed(error.to_string()),
    };
    let Some(entries) = value.get("ranges").and_then(Value::as_object) else {
        return failed(r#"expected {"ranges": {<figure key>: {"min"?, "max"?}}}"#.to_string());
    };
    let mut ranges = Ranges::default();
    for (key, entry) in entries {
        if !known.contains(&key.as_str()) {
            ranges.ignored.push((key.clone(), "unknown figure"));
            continue;
        }
        let bound = |name: &str| entry.get(name).and_then(Value::as_f64);
        let range = Range {
            min: bound("min"),
            max: bound("max"),
        };
        let target = bound("target");
        if let Some(target) = target {
            ranges.targets.insert(key.clone(), target);
        }
        if range.min.is_none() && range.max.is_none() {
            if target.is_none() {
                ranges
                    .ignored
                    .push((key.clone(), "needs a number min or max"));
            }
            continue;
        }
        ranges.bounds.insert(key.clone(), range);
    }
    ranges.ignored.sort();
    ranges
}

pub(super) fn figure_json(figure: &Figure, range: Option<Range>) -> Value {
    let range = range.filter(|_| figure.range_note.is_none());
    let state = match (figure.value.as_f64(), range) {
        (None, _) if figure.freshness == FreshnessState::NotMeasuredYet {} => "not_measured_yet",
        (None, _) => "not_collected",
        (Some(_), None) => "no_range",
        (Some(value), Some(range)) if range.holds(value) => "in",
        (Some(_), Some(_)) => "out",
    };
    let mut answer = serde_json::to_value(figure).expect("serialize figure");
    if matches!(figure.freshness, FreshnessState::Stale {}) {
        answer["stale"] = json!(true);
    }
    answer["range"] = range.map_or(Value::Null, Range::json);
    answer["state"] = json!(state);
    answer
}

pub(super) fn group_of(key: &str) -> Option<&'static str> {
    match key {
        "observability.unpriced_share" => Some("performance"),
        "storage.days_left"
        | "storage.archive_growth"
        | "storage.grew_most"
        | "storage.database_ratio"
        | "storage.test_database_bytes"
        | "storage.test_database_schemas" => Some("storage"),
        _ if key.starts_with("performance.") => Some("performance"),
        _ => None,
    }
}

pub(super) fn aged(lines: &mut [Line], statuses: &[kept::Status], now_ms: i64) {
    for figure in lines.iter_mut().flat_map(Line::figures_mut) {
        if let Some(status) =
            group_of(figure.key).and_then(|group| statuses.iter().find(|s| s.group == group))
        {
            figure.as_of_ms = status.as_of_ms;
            if !matches!(figure.freshness, FreshnessState::NotMeasuredYet {}) {
                figure.freshness = if status.stale(now_ms) {
                    FreshnessState::Stale {}
                } else {
                    FreshnessState::Fresh {}
                };
            }
        }
    }
}

pub(super) fn lines(
    storage: &Value,
    performance: &Value,
    observed: &Observed,
    restores_passed: Value,
    recoverability: Vec<Figure>,
) -> Vec<Line> {
    let mut lines = vec![
        performance_line(performance),
        storage_line(storage),
        observability_line(observed),
        Line {
            name: "recoverability",
            north_star: Figure::new(
                "recoverability.restores_passed",
                "Critical resources with a restore passed in 7 days",
                "count",
                restores_passed,
            ),
            guardrails: {
                let mut g = recoverability;
                g.push(Figure {
                    window: Some("7d"),
                    ..Figure::new(
                        "recoverability.drill_pass_rate",
                        "Backup & restore drill pass rate",
                        "share",
                        performance["drill_pass_rate"].clone(),
                    )
                });
                g
            },
        },
    ];
    count_not_measured(&mut lines);
    lines
}

pub(super) const RETIRED: [&str; 5] = [
    "storage.days_left",
    "storage.database_ratio",
    "storage.test_database_bytes",
    "storage.test_database_schemas",
    "observability.not_measured",
];
pub(super) const RETIRED_REASON: &str = "retired by the owner's core metric set (2026-11-14)";

const ALERT_FIGURES: [(&str, &str); 5] = [
    ("sustainability", "recoverability.cloud_bundle_age"),
    ("sustainability", "recoverability.nightly_age"),
    ("sustainability", "recoverability.nightly_red"),
    ("sustainability", "recoverability.session_backup_age"),
    ("sustainability", "recoverability.oldest_drill_age"),
];
const DIAGNOSTICS: [&str; 7] = [
    "storage.free_bytes",
    "storage.unowned_scratch_bytes",
    "storage.disk_fall",
    "storage.grew_most",
    "storage.archive_growth",
    "storage.leaked_test_schemas",
    "storage.landed_scratch_bytes",
];
const LEAKED_SCHEMAS: &str = "storage.leaked_test_schemas";
const READINGS: [(&str, &str); 1] = [("sustainability", USD_PER_LANDING)];
const USD_PER_LANDING: &str = "performance.usd_per_landing";
const UNPRICED_SHARE: &str = "observability.unpriced_share";
const PRICED_UNDER: f64 = 0.10;
const READING_NOTE: &str = "no range until use with no price is under 10%";
const NO_RANGE: [(&str, &str); 3] = [
    (
        "storage.free_bytes",
        "an alert of its own (disk_low, objective 204)",
    ),
    (
        "performance.usd_per_landing",
        "shown with no range until use with no price is under 10% (the owner's core metric set)",
    ),
    (
        "storage.landed_scratch_bytes",
        "a diagnostic with no range: whose scratch it is, never out (objective 232)",
    ),
];
const ALERTING_DIAGNOSTICS: [(&str, &str); 1] = [("storage.leaked_test_schemas", "storage")];

fn priced(share: Option<&Figure>) -> bool {
    share.is_some_and(|s| {
        !matches!(s.freshness, FreshnessState::Stale {})
            && s.value.as_f64().is_some_and(|v| v < PRICED_UNDER)
    })
}

pub(super) fn alerting_line(key: &str) -> Option<&'static str> {
    ALERTING_DIAGNOSTICS
        .iter()
        .find(|(diagnostic, _)| *diagnostic == key)
        .map(|(_, line)| *line)
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Set {
    pub(super) lines: Vec<Line>,
    pub(super) readings: Vec<(&'static str, Figure)>,
    pub(super) alert_figures: Vec<(&'static str, Figure)>,
    pub(super) diagnostics: Vec<Figure>,
}

impl Set {
    pub(super) fn figures(&self) -> impl Iterator<Item = &Figure> {
        self.lines
            .iter()
            .flat_map(Line::figures)
            .chain(self.readings.iter().map(|(_, figure)| figure))
            .chain(self.alert_figures.iter().map(|(_, figure)| figure))
            .chain(&self.diagnostics)
    }
}

pub(super) fn adopted_at(readings: &[Line], samples: &Value, now_ms: i64) -> Set {
    let now = readings
        .iter()
        .flat_map(Line::figures)
        .find(|figure| figure.key == LEAKED_SCHEMAS)
        .map_or(Value::Null, |figure| figure.value.clone());
    adopted(
        readings,
        zero_for_a_week(LEAKED_SCHEMAS, &now, samples, now_ms),
    )
}

fn adopted_lines(find: &dyn Fn(&str) -> Option<Figure>) -> Vec<Line> {
    let card = |k: &'static str, n: &'static str, u: &'static str| {
        find(k).unwrap_or_else(|| Figure::new(k, n, u, Value::Null))
    };
    let measured = |k: &'static str, n: &'static str, u: &'static str| {
        find(k).unwrap_or_else(|| Figure::not_measured_yet(k, n, u))
    };
    vec![
        Line {
            name: "storage",
            north_star: measured(
                "storage.bytes_per_landing",
                "Bytes a landing leaves behind",
                "bytes",
            ),
            guardrails: vec![
                measured("storage.rebuildable_bytes", "Rebuildable bytes", "bytes"),
                Figure::not_measured_yet("storage.kept_share", "Share kept on purpose", "share"),
            ],
        },
        Line {
            name: "performance",
            north_star: card(
                "performance.report_to_live",
                "Time from report to live",
                "ms",
            ),
            guardrails: vec![
                card("performance.gate_time", "Gate time per run", "ms"),
                card(
                    "performance.decided_nothing",
                    "Gate time that decided nothing",
                    "share",
                ),
                card(
                    "performance.first_pass",
                    "Landings that pass first time",
                    "share",
                ),
            ],
        },
        Line {
            name: "sustainability",
            north_star: card(
                "observability.interventions_per_agent_hour",
                "Human interventions per agent-hour",
                "ratio",
            ),
            guardrails: vec![
                card(
                    "recoverability.drill_pass_rate",
                    "Backup & restore drill pass rate",
                    "share",
                ),
                card(
                    "recoverability.restores_passed",
                    "Critical resources with a restore passed in 7 days",
                    "count",
                ),
                card("observability.unpriced_share", "Use with no price", "share"),
                card(
                    "recoverability.cloud_dump_age",
                    "Age of the newest database copy",
                    "ms",
                ),
            ],
        },
    ]
}

pub(super) fn adopted(readings: &[Line], leaked_quiet: bool) -> Set {
    let find = |key: &str| {
        readings
            .iter()
            .flat_map(Line::figures)
            .find(|figure| figure.key == key)
            .cloned()
    };
    let lines = adopted_lines(&find);
    let leaked = leaked_quiet.then_some(("storage", LEAKED_SCHEMAS));
    let priced = priced(find(UNPRICED_SHARE).as_ref());
    Set {
        lines,
        readings: READINGS
            .iter()
            .filter_map(|(line, key)| {
                find(key).map(|f| {
                    (
                        *line,
                        if priced {
                            f
                        } else {
                            Figure {
                                range_note: Some(READING_NOTE.to_string()),
                                ..f
                            }
                        },
                    )
                })
            })
            .collect(),
        alert_figures: ALERT_FIGURES
            .iter()
            .chain(&leaked)
            .filter_map(|(line, key)| find(key).map(|f| (*line, f)))
            .collect(),
        diagnostics: DIAGNOSTICS
            .iter()
            .filter(|key| !(leaked_quiet && **key == LEAKED_SCHEMAS))
            .filter_map(|key| find(key))
            .collect(),
    }
}

fn no_range(ranges: &mut Ranges, priced: bool) {
    for (key, reason) in NO_RANGE {
        if priced && key == USD_PER_LANDING {
            continue;
        }
        let had = ranges.bounds.remove(key).is_some()
            | ranges.targets.remove(key).is_some()
            | ranges.ignored.iter().any(|(ignored, _)| ignored == key);
        if had {
            ranges.ignored.retain(|(ignored, _)| ignored != key);
            ranges.ignored.push((key.to_string(), reason));
        }
    }
    ranges.ignored.sort();
}

pub(super) fn answer(
    set: &Set,
    ranges_file: &Value,
    contents: Result<Option<String>, String>,
    trends: &BTreeMap<String, Vec<Value>>,
) -> Value {
    let known: Vec<&str> = set.figures().map(|f| f.key).collect();
    let mut ranges = match contents {
        Ok(text) => {
            let mut ranges = parse_ranges(text.as_deref(), &known);
            no_range(
                &mut ranges,
                priced(set.figures().find(|f| f.key == UNPRICED_SHARE)),
            );
            ranges
        }
        Err(error) => Ranges {
            error: Some(error),
            ..Ranges::default()
        },
    };
    for (key, reason) in &mut ranges.ignored {
        if RETIRED.contains(&key.as_str()) && *reason == "unknown figure" {
            *reason = RETIRED_REASON;
        }
    }
    let with_range = |figure: &Figure| {
        let mut view = figure_json(figure, ranges.bounds.get(figure.key).copied());
        if let Some(target) = ranges.targets.get(figure.key) {
            view["target"] = number(*target);
        }
        view["trend"] = json!(trends.get(figure.key).cloned().unwrap_or_default());
        view
    };
    json!({
        "lines": set.lines.iter().map(|line| json!({
            "line": line.name,
            "north_star": with_range(&line.north_star),
            "guardrails": line.guardrails.iter().map(with_range).collect::<Vec<_>>(),
            "readings": set.readings.iter().filter(|(n, _)| *n == line.name)
                .map(|(_, f)| with_range(f)).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "alert_figures": set.alert_figures.iter().map(|(line, f)| {
            let mut view = with_range(f);
            view["line"] = json!(line);
            view
        }).collect::<Vec<_>>(),
        "diagnostics": set.diagnostics.iter().map(|f| {
            let mut view = with_range(f);
            if let Some(line) = alerting_line(f.key) {
                view["line"] = json!(line);
            }
            view
        }).collect::<Vec<_>>(),
        "ranges_file": ranges_file,
        "ranges_error": ranges.error,
        "ignored_ranges": ranges.ignored.iter()
            .map(|(key, reason)| json!({"key": key, "reason": reason}))
            .collect::<Vec<_>>(),
    })
}

fn ranges_path() -> Option<PathBuf> {
    crate::env_value("SPAWN_CORE_LINES_FILE")
        .map(PathBuf::from)
        .or_else(|| {
            crate::env_value("SPAWN_WORKSPACE_ROOT")
                .map(|root| PathBuf::from(root).join(RANGES_FILE))
        })
}

pub(super) fn read_ranges(path: Option<&Path>) -> Result<Option<String>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

pub(crate) fn queue_settings() -> Option<crate::scorecard::queue_posts::Settings> {
    let text = read_ranges(ranges_path().as_deref()).ok().flatten();
    crate::scorecard::queue_posts::settings(text.as_deref())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StorageBytesSettings {
    pub(crate) scratch_roots: Vec<PathBuf>,
    pub(crate) scratch_exclude: Vec<PathBuf>,
    pub(crate) quiet_hold_file: Option<PathBuf>,
    pub(crate) test_databases: Vec<(String, String)>,
}

pub(crate) fn storage_bytes_settings() -> Result<StorageBytesSettings, String> {
    let text = read_ranges(ranges_path().as_deref())?;
    Ok(storage_bytes_settings_of(
        text.as_deref(),
        crate::env_value("SPAWN_QUIET_HOLD_FILE"),
    ))
}

pub(crate) fn storage_bytes_settings_of(
    text: Option<&str>,
    quiet_env: Option<String>,
) -> StorageBytesSettings {
    let settings = unowned::settings(text);
    let quiet_hold_file = text
        .and_then(|t| serde_json::from_str::<Value>(t).ok())
        .and_then(|v| v["storage"]["quiet_hold_file"].as_str().map(str::to_string))
        .filter(|p| !p.trim().is_empty())
        .or_else(|| quiet_env.filter(|p| !p.trim().is_empty()))
        .map(PathBuf::from);
    let (plan, _) = unowned::plan(&settings);
    StorageBytesSettings {
        scratch_roots: settings.roots,
        scratch_exclude: settings.excludes,
        quiet_hold_file,
        test_databases: plan.servers,
    }
}

fn nightly_dir() -> Option<PathBuf> {
    crate::env_value("SPAWN_WORKSPACE_ROOT").map(|root| PathBuf::from(root).join("nightly"))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Parts {
    pub(crate) open: Option<Duration>,
    pub(crate) trends: Option<Duration>,
    pub(crate) facts: Option<Duration>,
    pub(crate) archive: Option<Duration>,
    pub(crate) cost: Option<Duration>,
    pub(crate) storage: Option<Duration>,
    pub(crate) unowned: Option<Duration>,
    pub(crate) health: Option<Duration>,
    pub(crate) lock_wait: Option<Duration>,
    pub(crate) performance: Option<&'static str>,
    pub(crate) performance_age_ms: Option<i64>,
    pub(crate) storage_age_ms: Option<i64>,
    pub(crate) aged: bool,
}

impl Parts {
    #[cfg(test)]
    pub(crate) fn sum(&self) -> Duration {
        [
            self.open,
            self.trends,
            self.facts,
            self.archive,
            self.cost,
            self.storage,
            self.unowned,
            self.health,
            self.lock_wait,
        ]
        .into_iter()
        .flatten()
        .sum()
    }

    pub(crate) fn ages(&mut self, statuses: &[kept::Status], now_ms: i64) {
        let age = |group: &str| {
            statuses
                .iter()
                .find(|s| s.group == group)
                .and_then(|s| s.age_ms(now_ms))
        };
        self.performance_age_ms = age("performance");
        self.storage_age_ms = age("storage");
        self.aged = !statuses.is_empty();
    }

    pub(crate) fn text(&self) -> String {
        let ms = |p: Option<Duration>| {
            p.map_or_else(|| "none".to_string(), |t| t.as_millis().to_string())
        };
        let age = |a: Option<i64>| a.map_or_else(|| "none".to_string(), |a| a.to_string());
        let ages = if self.aged {
            format!(
                " performance_age_ms={} storage_age_ms={}",
                age(self.performance_age_ms),
                age(self.storage_age_ms)
            )
        } else {
            String::new()
        };
        format!(
            "open_ms={} trends_ms={} facts_ms={} archive_ms={} cost_ms={} storage_ms={} \
unowned_ms={} health_ms={} lock_wait_ms={} performance={}{ages}",
            ms(self.open),
            ms(self.trends),
            ms(self.facts),
            ms(self.archive),
            ms(self.cost),
            ms(self.storage),
            ms(self.unowned),
            ms(self.health),
            ms(self.lock_wait),
            self.performance.unwrap_or("none"),
        )
    }
}

fn timed<T>(part: &mut Option<Duration>, work: impl FnOnce() -> T) -> T {
    let begun = Instant::now();
    let result = work();
    *part = Some(part.unwrap_or_default() + begun.elapsed());
    result
}

pub(super) fn core_lines() -> Result<Value, String> {
    core_lines_at(
        &*super::open_store()?,
        ranges_path().as_deref(),
        nightly_dir().as_deref(),
    )
}

fn reading_inner(recent_since: Option<i64>) -> Result<(Value, Parts), String> {
    let mut parts = Parts::default();
    let store = timed(&mut parts.open, super::open_store)?;
    let mut view = core_lines_timed(
        &store,
        ranges_path().as_deref(),
        nightly_dir().as_deref(),
        &mut parts,
    )?;
    if let Some(since) = recent_since {
        match timed(&mut parts.trends, || store.host_core_lines(since)) {
            Ok(samples) => view["recent_samples"] = samples,
            Err(error) => view["recent_samples_error"] = json!(super::err(error)),
        }
    }
    Ok((view, parts))
}

pub(crate) fn reading() -> Result<(Value, Parts), String> {
    reading_inner(None)
}

pub(crate) fn reading_with_samples(since: i64) -> Result<(Value, Parts), String> {
    reading_inner(Some(since))
}

pub(super) fn warm() -> String {
    let begun = Instant::now();
    let warmed = super::open_store()
        .and_then(|store| warm_at(&store, ranges_path().as_deref(), nightly_dir().as_deref()));
    let took = begun.elapsed().as_millis();
    match warmed {
        Ok(parts) => format!("core lines warmed in {took} ms: {}", parts.text()),
        Err(error) => format!("core lines not warmed ({took} ms): {error}"),
    }
}

pub(super) fn warm_at(
    store: &spawn_postgres::PostgresStore,
    path: Option<&Path>,
    nightly: Option<&Path>,
) -> Result<Parts, String> {
    let mut parts = Parts::default();
    core_lines_timed(store, path, nightly, &mut parts)?;
    Ok(parts)
}

pub(super) fn core_lines_at(
    store: &spawn_postgres::PostgresStore,
    path: Option<&Path>,
    nightly: Option<&Path>,
) -> Result<Value, String> {
    core_lines_timed(store, path, nightly, &mut Parts::default())
}

pub(super) fn core_lines_timed(
    store: &spawn_postgres::PostgresStore,
    path: Option<&Path>,
    nightly: Option<&Path>,
    parts: &mut Parts,
) -> Result<Value, String> {
    let now_ms = super::now_ms();
    let contents = timed(&mut parts.open, || read_ranges(path));
    let text = contents.as_ref().ok().and_then(Option::as_deref);
    let samples = timed(&mut parts.trends, || {
        store
            .host_core_lines(samples_since(now_ms))
            .map(|samples| (samples, store.first_deploy_finished_ms().ok().flatten()))
    })
    .map_err(super::err)?;
    let (figures, extras) = lines_at(store, nightly, text, &samples.0, now_ms, parts)?;
    let set = adopted_at(&figures, &samples.0, now_ms);
    let samples = measured_samples(samples.0, samples.1);
    let file = path.map_or(Value::Null, |p| json!(p.display().to_string()));
    let mut view = answer(&set, &file, contents, &trends(&samples, now_ms));
    view["drills"] = extras.drills;
    if !extras.groups.is_empty() {
        view["groups"] = Value::Array(extras.groups);
    }
    view["scratch"] = extras.scratch;
    view["test_schemas"] = extras.test_schemas;
    if let Some(ignored) = view["ignored_ranges"].as_array_mut() {
        for (name, why) in extras.refused {
            ignored.push(json!({
                "key": format!("storage.test_database_url_files.{name}"),
                "reason": why,
            }));
        }
    }
    Ok(view)
}

struct Extras {
    drills: Value,
    groups: Vec<Value>,
    scratch: Value,
    test_schemas: Value,
    refused: Vec<(String, String)>,
}

fn lines_at(
    store: &spawn_postgres::PostgresStore,
    nightly: Option<&Path>,
    file: Option<&str>,
    samples: &Value,
    now_ms: i64,
    parts: &mut Parts,
) -> Result<(Vec<Line>, Extras), String> {
    let mut storage = timed(&mut parts.storage, || super::storage::report(store, now_ms))?;
    storage["readings"] = timed(&mut parts.storage, || {
        store
            .host_storage_bytes()
            .map_err(|error| eprintln!("core-lines: the storage readings: {error}"))
            .unwrap_or(Value::Null)
    });
    let unowned = timed(&mut parts.unowned, || unowned::now(file, now_ms));
    let reading = unowned.reading.as_deref();
    let pairs = unowned::claimed_pairs(reading);
    let landed = if pairs.is_empty() {
        Some(Vec::new())
    } else {
        store
            .claimed_landed(&pairs)
            .map_err(|error| eprintln!("core-lines: the claimed folders' landings: {error}"))
            .ok()
    };
    storage["unowned_scratch_bytes"] = reading.map_or(Value::Null, unowned::Reading::unowned_bytes);
    storage["leaked_test_schemas"] = reading.map_or(Value::Null, unowned::Reading::leaked);
    storage["landed_scratch"] = unowned::landed_scratch(reading, landed.as_deref());
    disk::with_disk(&mut storage, samples, now_ms);
    let (performance, cost_total) = performance_now(store, now_ms, parts);
    let interventions = timed(&mut parts.health, || {
        let (name, window) =
            crate::scorecard::interventions::window_of(Some("24h"), None, || Ok(now_ms))?;
        crate::scorecard::interventions::measure(store, name, window)
    })
    .map_err(|failure| match failure {
        crate::scorecard::Failure::Request(e) | crate::scorecard::Failure::Record(e) => e,
    })?;
    let counts = timed(&mut parts.health, || {
        store
            .needs_judged(now_ms - observability::WEEK_MS)
            .map_err(|error| eprintln!("core-lines: the needs judged: {error}"))
            .ok()
    });
    let (needs_you_right, needs_judged) = observability::judged_share(counts.as_ref());
    let first = timed(&mut parts.health, || {
        store
            .first_core_lines_value(observability::NEEDS_YOU_RIGHT)
            .map_err(|error| eprintln!("core-lines: the first judged value: {error}"))
            .ok()
            .flatten()
    });
    let observed = Observed {
        cost_total,
        human_per_agent_hour: interventions["per_agent_hour"].clone(),
        needs_range_note: observability::range_note(first, &needs_you_right, now_ms),
        needs_you_right,
        needs_judged,
    };
    let (backups, facts, drills) = timed(&mut parts.facts, || {
        store.newest_backups().map(|backups| {
            (
                backups,
                nightly_facts(nightly),
                drills::read(store, file, now_ms),
            )
        })
    })
    .map_err(super::err)?;
    let mut guardrails = recoverability(&backups, facts.as_deref(), now_ms);
    guardrails.extend(drills.guardrails);
    let mut figures = lines(
        &storage,
        &performance,
        &observed,
        drills.north_star.value,
        guardrails,
    );
    for star in figures.iter_mut().map(|line| &mut line.north_star) {
        if star.key == "recoverability.restores_passed" {
            star.of = drills.north_star.of;
            star.note.clone_from(&drills.north_star.note);
        }
    }
    let statuses = kept::statuses();
    aged(&mut figures, &statuses, now_ms);
    parts.ages(&statuses, now_ms);
    Ok((
        figures,
        Extras {
            groups: statuses.iter().map(|s| s.json(now_ms)).collect(),
            drills: drills.list,
            scratch: unowned::scratch_json(&unowned.plan, reading, landed.as_deref()),
            test_schemas: unowned::test_schemas_json(reading),
            refused: unowned.refused,
        },
    ))
}

const SWEEP_BOUND: scratch::Bound = scratch::Bound {
    entries: 50_000_000,
    time: Duration::from_mins(10),
};

pub(crate) struct ClaimedScratch {
    pub(crate) folders: Vec<(PathBuf, crate::scratch_owner::Claim)>,
    pub(crate) landed: Vec<(i64, i64)>,
}

pub(crate) fn claimed_scratch(now_ms: i64) -> Result<ClaimedScratch, String> {
    let text = read_ranges(ranges_path().as_deref())?;
    let settings = unowned::settings(text.as_deref());
    if settings.roots.is_empty() {
        return Err("the Core lines file names no storage.scratch_roots".to_string());
    }
    let never = scratch::never_counted(&crate::storage::projects_path());
    let walk = scratch::walk(
        &settings.roots,
        &settings.excludes,
        &never,
        now_ms,
        &crate::integrate::still_runs,
        SWEEP_BOUND,
    )?;
    let mut places = never;
    places.extend(crate::env_value("HOME").map(PathBuf::from));
    let folders: Vec<_> = walk
        .claimed
        .into_iter()
        .filter(|c| scratch::sweepable(&c.path, &settings.roots, &settings.excludes, &places))
        .map(|c| (c.path, c.claim))
        .collect();
    let pairs: Vec<(i64, i64)> = folders.iter().filter_map(|(_, c)| c.pair()).collect();
    if pairs.is_empty() {
        return Ok(ClaimedScratch {
            folders,
            landed: Vec::new(),
        });
    }
    let no_url = |why: String| {
        if why.contains("://") {
            "(its error names a URL, not shown)".to_string()
        } else {
            why
        }
    };
    let landed = super::open_store()
        .map_err(|why| format!("the store cannot be opened: {}", no_url(why)))?
        .claimed_landed(&pairs)
        .map_err(|error| {
            format!(
                "the store's landings cannot be read: {}",
                no_url(error.to_string())
            )
        })?;
    Ok(ClaimedScratch { folders, landed })
}

pub(super) fn values_of(set: &Set) -> Map<String, Value> {
    set.figures()
        .filter(|f| !f.value.is_null() && !matches!(f.freshness, FreshnessState::Stale {}))
        .map(|f| (f.key.to_string(), f.value.clone()))
        .collect()
}

pub(crate) fn sample_values() -> Result<Map<String, Value>, String> {
    let store = super::open_store()?;
    let contents = read_ranges(ranges_path().as_deref());
    let text = contents.as_ref().ok().and_then(Option::as_deref);
    let now_ms = super::now_ms();
    let samples = store
        .host_core_lines(samples_since(now_ms))
        .map_err(super::err)?;
    let (lines, _) = lines_at(
        &store,
        nightly_dir().as_deref(),
        text,
        &samples,
        now_ms,
        &mut Parts::default(),
    )?;
    Ok(values_of(&adopted_at(&lines, &samples, now_ms)))
}

#[cfg(test)]
mod tests {
    use super::{Figure, FreshnessState, Observed, Parts, figure_json, lines, parse_ranges};
    use serde_json::{Value, json};

    const KNOWN: [&str; 3] = ["a.one", "a.two", "a.three"];

    #[test]
    fn core_lines_ranges_states_and_parts_timing_matrix() {
        let state = |value: Value, range: &str| -> String {
            let ranges = parse_ranges(
                Some(&format!(r#"{{"ranges": {{"a.one": {range}}}}}"#)),
                &KNOWN,
            );
            let fig = Figure::new("a.one", "One", "count", value);
            figure_json(&fig, ranges.bounds.get("a.one").copied())["state"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(state(json!(5), r#"{"min": 0, "max": 10}"#), "in");
        assert_eq!(state(json!(25), r#"{"min": 0, "max": 10}"#), "out");
        assert_eq!(
            state(Value::Null, r#"{"min": 0, "max": 10}"#),
            "not_collected"
        );
        let stale_fig = figure_json(
            &Figure {
                freshness: FreshnessState::Stale {},
                ..Figure::new("a.one", "One", "count", json!(5))
            },
            None,
        );
        assert_eq!(stale_fig["stale"], json!(true));
        let fresh = figure_json(&Figure::new("a.one", "One", "count", json!(5)), None);
        assert!(fresh.get("stale").is_none() && fresh.get("freshness").is_none());
        let unmeasured = figure_json(&Figure::not_measured_yet("a.one", "One", "count"), None);
        assert_eq!(unmeasured["state"], json!("not_measured_yet"));
        assert!(unmeasured.get("stale").is_none());

        let all = lines(
            &json!({}),
            &Value::Null,
            &Observed::default(),
            Value::Null,
            vec![],
        );
        assert!(!all.is_empty());
        assert_eq!(Parts::default().sum(), std::time::Duration::ZERO);
    }
}
