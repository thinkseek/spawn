//! `guardrail_out_of_range` (objective 089): a Core lines figure held out of
//! its healthy range raises one alert, and it clears once held back in.
//!
//! Every `SPAWN_ALERT_GUARDRAIL_SECS` (default 300) the step reads the Core
//! lines figures, the same `GET /api/core-lines` gives, by the same code
//! ([`crate::serve::core_lines::reading`]), the ranges file read at each
//! reading. A figure `out` at every reading for `SPAWN_GUARDRAIL_RAISE_SECS`
//! (default 7200) opens one alert: subject `guardrail <key>`, key
//! `guardrail_out_of_range:<key>:<out since ms>`, evidence `{line, key, name,
//! value, range, out_since_ms, reading_ms}`. A reading not `out` (in range,
//! no range, no value) restarts the count. An open alert clears once its
//! figure has not been `out` at any reading for `SPAWN_GUARDRAIL_CLEAR_SECS`
//! (default 3600), that reading its evidence `{key, state, value, range,
//! reading_ms}`; a reading `out` again restarts that count. An open alert
//! whose figure is no longer in the answer clears at the next reading,
//! `{key, state: "gone", reading_ms}`. The holds keep a figure near its limit
//! from raising and clearing every hour: Needs you being right is the
//! observability north star.
//!
//! The counts live in the step's memory, and a restarted loop adopts an
//! alert the record already holds open (one open per figure, across
//! restarts). A reading that fails is a line in the loop's log and decides
//! nothing.
//!
//! A restart does not restart the raise hold (objective 192): every deploy
//! restarts the loop, mostly within the hold, so a count kept in memory alone
//! never completed. The loop's first reading carries the hourly
//! `host.core_lines` samples of the hold plus two sample periods
//! ([`crate::serve::core_lines::reading_with_samples`]), and at it each
//! figure out of range, not stale and not counted yet takes its out-since
//! from them ([`out_since`]): the oldest sample of the newest unbroken run
//! out of its current range that reaches the reading. A sample in range, one
//! that does not carry the figure as a number, or a gap of more than two
//! periods (from the reading to the newest sample, or between two) ends the
//! run; without one the count starts at that reading, as before. This is
//! done once per loop, whatever it finds; a samples error is a line in the
//! loop's log, and the holds start then. It is an estimate from samples, not
//! proof of time out of range: the seeded out-since is never before a
//! sample that saw the figure out, but a dip back in range between two
//! hourly samples is not seen. The alert fires once the seeded time is a
//! hold old: never later than before, with the same key, text and evidence
//! (`out_since_ms` the seeded time).
//!
//! A judged stretch keeps its key (objective 192 (5)): a figure whose newest
//! alert the owner judged while open (its cleared evidence `{judged}`, from
//! the alert rows the loop starts with) keeps that alert's out-since, so it
//! is not raised again, the seeding window having slid past where the
//! stretch began. A loop that keeps running does the same (objective 209):
//! an `alert.judged` record (a verdict other than `right`) of an open alert
//! it knows keeps that alert's out-since, unless this loop already read the
//! figure in range after it (the alert was open in its clear hold, its
//! stretch ended). Every fresh reading that finds the figure out takes the
//! judged out-since, so its key is known and no reading out raises it again,
//! however long the figure stays out. Only positive evidence ends it: a
//! fresh reading with the figure in range (`in`; no range, no value and a
//! stale figure are none, before or after a reading out), or a sample in
//! range after that out-since among a restarted loop's first reading's
//! samples (none for a figure with no range now). A samples error keeps it.
//! Ended, the next stretch out is new, from that reading or seeded from the
//! samples at the first reading as above.
//!
//! A reading is the whole answer (the 7-day Scorecard with its transcript
//! walk, the cost window, the storage report...), and its one-minute cache
//! has always expired at the step's 300 s, so it never runs inside a pass
//! (cc-astra A18): it runs on a thread of its own, on the dashboard's
//! read-only connection and its statement timeout, as 090's sampler does
//! ([`crate::core_lines_sample`]). Each check only looks whether it has come
//! back, and the step looks again every [`POLL_MS`] while it runs; a reading
//! back is said with two times (cc-astra A24): how long its worker took to
//! compute it, and how long after its start the step saw it, which adds
//! the wait for the step's next look (`alerts: core lines read:
//! compute_ms=<n> observed_ms=<n>`), and decides at that check. One not back after [`READ_LIMIT_MS`] is given
//! up and decides nothing, and no other starts until its thread has ended,
//! so a slow reading never piles up threads; the pass never waits on it nor
//! on the performance figures' lock it may hold.
//!
//! A figure of a kept group past its stale line (`stale`, crate
//! serve/core_lines/kept.rs) neither raises nor counts toward clearing: its
//! value is not current. The group itself is seen instead
//! (sync/design-core-lines-kept-figures.md): `core_lines_stale`, one per
//! group of the answer's `groups`, subject `core lines <group>`, key
//! `core_lines_stale:<group>:<stale since ms>`, evidence `{group, as_of_ms,
//! age_ms, every_ms, stale_ms, last_error, reading_ms}`, raised at the first
//! reading that finds the group stale (no hold: stale is already its stale
//! line of failures), once per occurrence. It clears at the first reading
//! that finds the group not stale (`{group, state: "fresh", as_of_ms,
//! reading_ms}`), or no longer in the answer (`state: "gone"`). A restarted
//! loop adopts an open one from the record, by its subject, as the range
//! alerts are.

use serde_json::{Value, json};

use super::{Event, Monitor};
use crate::core_lines_sample::Reading as Pending;
use crate::serve::core_lines::Parts;
use std::sync::mpsc::TryRecvError;

/// How long a reading may take before it is given up: as long as the
/// sampler's.
pub(super) const READ_LIMIT_MS: i64 = crate::core_lines_sample::READ_LIMIT_MS;

/// A reading's answer with how long each of its parts took.
type Timed = (Value, Parts);

/// How soon the step looks again while a reading runs (#111).
pub(super) const POLL_MS: i64 = 250;

/// The step's Core lines readings: the one in flight (when it started, by
/// the step's clock and the host's), and one given up whose thread may
/// still run.
#[derive(Default)]
pub(super) struct Reads {
    reading: Option<(Pending<Timed>, i64, std::time::Instant)>,
    abandoned: Option<Pending<Timed>>,
    /// When the step looks again, while a reading runs.
    poll_ms: Option<i64>,
}

impl Reads {
    /// Whether a reading is in flight.
    pub(super) fn in_flight(&self) -> bool {
        self.reading.is_some()
    }

    /// When the step should look again: while a reading runs, shortly.
    pub(super) fn poll_ms(&self) -> Option<i64> {
        self.reading.as_ref().and(self.poll_ms)
    }
}

/// The alert's kind.
pub(super) const KIND: &str = "guardrail_out_of_range";

/// A kept group past its stale line.
pub(super) const STALE_KIND: &str = "core_lines_stale";

/// One figure of a reading, as the step reads it.
#[derive(Debug, Clone, PartialEq)]
struct Reading {
    line: String,
    key: String,
    name: String,
    unit: String,
    value: Value,
    range: Value,
    state: String,
    /// Its kept group is past its stale line.
    stale: bool,
}

/// Every figure of an answer of `GET /api/core-lines` the step watches
/// (objective 176): the lines' north stars and guardrails, the figures
/// demoted to an alert (`alert_figures`), and the diagnostics that carry a
/// line (leaked test schemas, until objective 182), each under its line.
/// Any other diagnostic raises nothing.
fn figures(answer: &Value) -> Vec<Reading> {
    let reading = |line: &str, figure: &Value| {
        Some(Reading {
            line: line.to_string(),
            key: figure["key"].as_str()?.to_string(),
            name: figure["name"].as_str().unwrap_or_default().to_string(),
            unit: figure["unit"].as_str().unwrap_or_default().to_string(),
            value: figure["value"].clone(),
            range: figure["range"].clone(),
            state: figure["state"].as_str().unwrap_or_default().to_string(),
            stale: figure["stale"] == true,
        })
    };
    let mut figures: Vec<Reading> = answer["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|line| {
            let name = line["line"].as_str().unwrap_or_default();
            std::iter::once(&line["north_star"])
                .chain(line["guardrails"].as_array().into_iter().flatten())
                .filter_map(|figure| reading(name, figure))
                .collect::<Vec<_>>()
        })
        .collect();
    for list in ["alert_figures", "diagnostics"] {
        for figure in answer[list].as_array().into_iter().flatten() {
            if let Some(line) = figure["line"].as_str() {
                figures.extend(reading(line, figure));
            }
        }
    }
    figures
}

/// A value in its unit's words, as the card says it (web/src/coreLines.ts),
/// roughly: sizes, spans, percents and dollars.
fn words(unit: &str, value: &Value) -> String {
    let Some(number) = value.as_f64() else {
        return "no value".to_string();
    };
    match unit {
        "bytes" | "bytes_per_day" => {
            let size = if (0.0..1.8e19).contains(&number) {
                // A non-negative size within u64 converts as whole bytes.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let bytes = number as u64;
                super::databases::size_text(bytes)
            } else {
                format!("{number} bytes")
            };
            if unit == "bytes_per_day" {
                format!("{size} a day")
            } else {
                size
            }
        }
        "days" => format!("{number:.0} days"),
        "ratio" => format!("{number:.1}×"),
        "ms" => {
            let minutes = (number / 60_000.0).round();
            if minutes < 60.0 {
                format!("{minutes:.0} min")
            } else {
                format!(
                    "{:.0} h {:.0} min",
                    (minutes / 60.0).floor(),
                    minutes % 60.0
                )
            }
        }
        "share" => format!("{:.1}%", number * 100.0),
        "usd" => format!("${number:.2}"),
        _ => format!("{number}"),
    }
}

/// A range in its unit's words: "<min> or more", "<max> or less", "between
/// <min> and <max>".
fn range_words(unit: &str, range: &Value) -> String {
    match (range.get("min"), range.get("max")) {
        (Some(min), Some(max)) => format!("between {} and {}", words(unit, min), words(unit, max)),
        (Some(min), None) => format!("{} or more", words(unit, min)),
        (None, Some(max)) => format!("{} or less", words(unit, max)),
        (None, None) => "no range set".to_string(),
    }
}

/// The figure an open `guardrail_out_of_range` alert is about: its
/// evidence's `key`, else its subject's.
fn figure_of(subject: &str, evidence: &Value) -> String {
    evidence["key"].as_str().map_or_else(
        || {
            subject
                .strip_prefix("guardrail ")
                .unwrap_or(subject)
                .to_string()
        },
        str::to_string,
    )
}

/// The line that says a reading came back (cc-astra A24): `computed`, the
/// worker's own time around the calculation (none when it ended without
/// one), `observed`, from its start until the step saw it, and how long
/// each part of it took (all none for a reading that failed).
fn read_line(
    computed: Option<std::time::Duration>,
    observed: std::time::Duration,
    parts: &Parts,
) -> String {
    let compute_ms =
        computed.map_or_else(|| "none".to_string(), |took| took.as_millis().to_string());
    format!(
        "alerts: core lines read: compute_ms={compute_ms} observed_ms={} {}",
        observed.as_millis(),
        parts.text()
    )
}

/// The figure's bounds in `range` (`{min?, max?}`), `None` without one.
fn bounds(range: &Value) -> Option<(Option<f64>, Option<f64>)> {
    let bounds = (
        range.get("min").and_then(Value::as_f64),
        range.get("max").and_then(Value::as_f64),
    );
    (bounds != (None, None)).then_some(bounds)
}

/// Whether `value` lies within `bounds`, bounds included.
fn within((min, max): (Option<f64>, Option<f64>), value: f64) -> bool {
    min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max)
}

/// The samples' `(at_ms, the figure's number)`, oldest first, up to `now`
/// (`[]` when `samples` is no list).
fn sampled(samples: &Value, key: &str, now: i64) -> Vec<(i64, Option<f64>)> {
    let mut list: Vec<(i64, Option<f64>)> = samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|sample| {
            let at = sample["at_ms"].as_i64()?;
            (at <= now).then(|| (at, sample["values"][key].as_f64()))
        })
        .collect();
    list.sort_by_key(|(at, _)| *at);
    list
}

/// When figure `key` has been out of `range` (its current range) by the
/// `host.core_lines` `samples` (`[{at_ms, values}]`) at `now`: the time of
/// the oldest sample of the newest unbroken run of samples out of it, the
/// run reaching `now`. A sample in range, a sample not carrying the figure
/// as a number, or a gap of more than two `period_ms` (from `now` to the
/// newest sample, or between two samples) ends the run. `None` without such
/// a run, or without a range.
pub(super) fn out_since(
    samples: &Value,
    key: &str,
    range: &Value,
    now: i64,
    period_ms: i64,
) -> Option<i64> {
    let bounds = bounds(range)?;
    let gap = period_ms.saturating_mul(2);
    let mut reached = now;
    let mut since = None;
    for (at, value) in sampled(samples, key, now).into_iter().rev() {
        if reached.saturating_sub(at) > gap {
            break;
        }
        match value {
            Some(value) if !within(bounds, value) => {
                since = Some(at);
                reached = at;
            }
            _ => break,
        }
    }
    since
}

/// Whether a sample after `after` has figure `key` back within `range` (its
/// current range): positive evidence a judged stretch ended. Never for a
/// figure with no range.
fn back_after(samples: &Value, key: &str, range: &Value, after: i64) -> bool {
    let Some(bounds) = bounds(range) else {
        return false;
    };
    sampled(samples, key, i64::MAX)
        .into_iter()
        .any(|(at, value)| at > after && value.is_some_and(|value| within(bounds, value)))
}

impl Monitor {
    /// The figures are due at `now`: start a reading on a thread of its
    /// own ([`crate::serve::core_lines::reading`]); the loop's first one
    /// carries the samples since the hold plus two sample periods ago
    /// ([`crate::serve::core_lines::reading_with_samples`], objective 192).
    pub(super) fn start_guardrails(&mut self, now: i64) {
        if self.guardrail_seed == super::state::GuardrailSeed::Seeded {
            self.start_guardrails_with(now, || Pending::spawn(crate::serve::core_lines::reading));
        } else {
            let (period, _) = crate::core_lines_sample::every_ms_from_env();
            let since = now
                .saturating_sub(self.settings.guardrail_raise_ms)
                .saturating_sub(period.saturating_mul(2));
            self.start_guardrails_with(now, || {
                Pending::spawn(move || crate::serve::core_lines::reading_with_samples(since))
            });
        }
    }

    /// The judged stretches in the alert `rows` the loop starts with (the
    /// store's, oldest first): each figure whose newest
    /// `guardrail_out_of_range` alert was cleared by a judgement (its
    /// cleared evidence `{judged}`), with that alert's out-since.
    pub(super) fn seed_judged(&mut self, rows: &Value) {
        let mut newest: std::collections::BTreeMap<String, (i64, Option<i64>)> =
            std::collections::BTreeMap::new();
        for row in rows.as_array().into_iter().flatten() {
            if row["kind"] != KIND {
                continue;
            }
            let figure = figure_of(row["subject"].as_str().unwrap_or(""), &row["evidence"]);
            let fired = row["fired_at_ms"].as_i64().unwrap_or(0);
            let judged = row["cleared_evidence"]["judged"]
                .is_string()
                .then(|| row["evidence"]["out_since_ms"].as_i64())
                .flatten();
            if newest.get(&figure).is_none_or(|(at, _)| fired >= *at) {
                newest.insert(figure, (fired, judged));
            }
        }
        for (figure, (_, judged)) in newest {
            if let Some(since) = judged {
                self.guardrail_judged.insert(figure, since);
            }
        }
    }

    /// An open `guardrail_out_of_range` alert (`subject`, `evidence`) the
    /// owner judged while this loop runs (objective 209 (1)): its figure
    /// keeps the alert's out-since as a judged stretch, as a restarted loop
    /// seeds it from the alert rows ([`Monitor::seed_judged`]). Unless this
    /// loop read the figure in range after that out-since: the stretch had
    /// ended (the alert was still open in its clear hold), and nothing is
    /// kept.
    pub(super) fn judged_stretch(&mut self, subject: &str, evidence: &Value) {
        let figure = figure_of(subject, evidence);
        let Some(since) = evidence["out_since_ms"].as_i64() else {
            return;
        };
        if self
            .guardrail_in
            .get(&figure)
            .is_some_and(|back| *back > since)
        {
            return;
        }
        self.guardrail_judged.insert(figure, since);
    }

    /// Start a reading through `start`, unless one is in flight or one
    /// given up still runs (then this turn has none).
    pub(super) fn start_guardrails_with(
        &mut self,
        now: i64,
        start: impl FnOnce() -> Pending<Timed>,
    ) {
        let reads = &mut self.guardrail_reads;
        if reads.abandoned.as_ref().is_some_and(|old| !old.running()) {
            reads.abandoned = None;
        }
        if reads.reading.is_some() || reads.abandoned.is_some() {
            return;
        }
        // Its clock starts before its thread does, so the time the step sees
        // holds the whole computation.
        let begun = std::time::Instant::now();
        reads.reading = Some((start(), now, begun));
        reads.poll_ms = Some(now.saturating_add(POLL_MS));
    }

    /// Look at the reading in flight, never waiting: one back decides on
    /// the alerts at `now`, said with how long it took; one over the limit
    /// is given up.
    pub(super) fn poll_guardrails(
        &mut self,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let Some((pending, started, begun)) = self.guardrail_reads.reading.take() else {
            return;
        };
        let reading = match pending.try_answer() {
            Err(TryRecvError::Empty) => {
                if now.saturating_sub(started) < READ_LIMIT_MS {
                    self.guardrail_reads.reading = Some((pending, started, begun));
                    self.guardrail_reads.poll_ms = Some(now.saturating_add(POLL_MS));
                } else {
                    self.guardrail_reads.abandoned = Some(pending);
                    self.guardrail_reads.poll_ms = None;
                    lines.push(format!(
                        "alerts: the core lines' reading took over {} s: given up, it decides nothing",
                        READ_LIMIT_MS / 1000
                    ));
                }
                return;
            }
            Err(TryRecvError::Disconnected) => {
                Err("the reading ended without an answer".to_string())
            }
            Ok(reading) => reading,
        };
        self.guardrail_reads.poll_ms = None;
        let parts = reading
            .as_ref()
            .map(|(_, parts)| *parts)
            .unwrap_or_default();
        lines.push(read_line(pending.computed(), begun.elapsed(), &parts));
        self.guardrail_events(now, reading.map(|(answer, _)| answer), out, lines);
    }

    /// `guardrail_out_of_range`, from one reading (the answer of `GET
    /// /api/core-lines`, or why it could not be read).
    pub(super) fn guardrail_events(
        &mut self,
        now: i64,
        reading: Result<Value, String>,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let answer = match reading {
            Ok(answer) => answer,
            Err(error) => {
                lines.push(format!(
                    "alerts: the core lines' figures: {}",
                    super::scrub(&error)
                ));
                return;
            }
        };
        let figures = figures(&answer);
        let seeding = self.seeding(&answer, &figures, lines);
        for figure in &figures {
            if figure.stale {
                // Not current: it neither raises nor clears; the stale
                // group's own alert says so.
                continue;
            }
            let subject = format!("guardrail {}", figure.key);
            let open = self.open_keys(KIND, &subject);
            if figure.state == "out" {
                self.guardrail_back.remove(&figure.key);
                let since = self.out_since_of(figure, now, seeding.as_ref());
                // The stretch's alert, once judged by the owner (objective
                // 092), is not open and is not raised again: the next stretch
                // out of range is a new occurrence.
                let key = format!("{KIND}:{}:{since}", figure.key);
                if open.is_empty()
                    && !self.known.contains_key(&key)
                    && now.saturating_sub(since) >= self.settings.guardrail_raise_ms
                {
                    let line = figure.line.clone();
                    out.push(Event::Fire {
                        key,
                        kind: KIND,
                        text: format!(
                            "guardrail out of range: {line}'s {} is {}, out of its range ({}) \
                             since {}",
                            figure.name,
                            words(&figure.unit, &figure.value),
                            range_words(&figure.unit, &figure.range),
                            crate::scorecard::time::format_rfc3339(since)
                        ),
                        subject,
                        evidence: json!({
                            "line": line, "key": figure.key, "name": figure.name,
                            "value": figure.value, "range": figure.range,
                            "out_since_ms": since, "reading_ms": now,
                        }),
                        notice: false,
                    });
                }
            } else {
                self.guardrail_out.remove(&figure.key);
                if figure.state == "in" {
                    // Positive evidence the judged stretch ended; no range,
                    // no value end nothing (objective 209 (2)).
                    self.guardrail_judged.remove(&figure.key);
                    self.guardrail_in.insert(figure.key.clone(), now);
                }
                if open.is_empty() {
                    self.guardrail_back.remove(&figure.key);
                    continue;
                }
                let since = *self.guardrail_back.entry(figure.key.clone()).or_insert(now);
                if now.saturating_sub(since) >= self.settings.guardrail_clear_ms {
                    self.guardrail_back.remove(&figure.key);
                    for key in open {
                        out.push(Event::Clear {
                            key,
                            evidence: json!({
                                "key": figure.key, "state": figure.state,
                                "value": figure.value, "range": figure.range,
                                "reading_ms": now,
                            }),
                        });
                    }
                }
            }
        }
        // An open alert whose figure the answer no longer has.
        let present: std::collections::BTreeSet<&str> =
            figures.iter().map(|figure| figure.key.as_str()).collect();
        let gone: Vec<(String, String)> = self
            .known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == KIND)
            .map(|(key, row)| (key.clone(), figure_of(&row.subject, &row.evidence)))
            .filter(|(_, figure)| !present.contains(figure.as_str()))
            .collect();
        for (key, figure) in gone {
            self.guardrail_out.remove(&figure);
            self.guardrail_back.remove(&figure);
            out.push(Event::Clear {
                key,
                evidence: json!({"key": figure, "state": "gone", "reading_ms": now}),
            });
        }
        self.stale_events(now, &answer, out);
    }

    /// Since when `figure`, out at `now`, has been out: a judged stretch's
    /// out-since (taken by every fresh reading out, kept until a reading in
    /// range ends it: objective 209 (2)), else its count, else, at the first
    /// reading, the samples' ([`out_since`]), else now.
    fn out_since_of(&mut self, figure: &Reading, now: i64, seeding: Option<&(Value, i64)>) -> i64 {
        if let Some(since) = self.guardrail_judged.get(&figure.key) {
            let since = *since;
            self.guardrail_out.insert(figure.key.clone(), since);
            return since;
        }
        if let Some(since) = self.guardrail_out.get(&figure.key) {
            return *since;
        }
        let since = seeding
            .and_then(|(samples, period)| {
                out_since(samples, &figure.key, &figure.range, now, *period)
            })
            .unwrap_or(now);
        self.guardrail_out.insert(figure.key.clone(), since);
        since
    }

    /// At the loop's first answered reading (once per loop): its samples
    /// and the sample period, `None` at any other reading or when the
    /// samples could not be read (said, and each hold starts now). A judged
    /// stretch with a sample in range after its out-since is ended here.
    fn seeding(
        &mut self,
        answer: &Value,
        figures: &[Reading],
        lines: &mut Vec<String>,
    ) -> Option<(Value, i64)> {
        if self.guardrail_seed == super::state::GuardrailSeed::Seeded {
            return None;
        }
        self.guardrail_seed = super::state::GuardrailSeed::Seeded;
        if let Some(error) = answer["recent_samples_error"].as_str() {
            lines.push(format!(
                "alerts: the guardrails' samples: {}; each hold starts at this reading",
                super::scrub(error)
            ));
            return None;
        }
        let samples = answer["recent_samples"].clone();
        let (period, _) = crate::core_lines_sample::every_ms_from_env();
        self.guardrail_judged.retain(|key, since| {
            !figures
                .iter()
                .find(|figure| &figure.key == key)
                .is_some_and(|figure| back_after(&samples, key, &figure.range, *since))
        });
        Some((samples, period))
    }

    /// `core_lines_stale`, from one reading's `groups`.
    fn stale_events(&self, now: i64, answer: &Value, out: &mut Vec<Event>) {
        let groups: Vec<&Value> = answer["groups"].as_array().into_iter().flatten().collect();
        for group in &groups {
            let Some(name) = group["group"].as_str() else {
                continue;
            };
            let subject = format!("core lines {name}");
            let open = self.open_keys(STALE_KIND, &subject);
            if group["stale"] == true {
                let since = group["stale_since_ms"].as_i64().unwrap_or(now);
                let key = format!("{STALE_KIND}:{name}:{since}");
                if !open.is_empty() || self.known.contains_key(&key) {
                    continue;
                }
                let as_of = group["as_of_ms"].as_i64();
                let error = group["last_error"].as_str().map(super::scrub);
                out.push(Event::Fire {
                    key,
                    kind: STALE_KIND,
                    text: format!(
                        "core lines: the {name} figures are stale: {}; the refresh {}",
                        as_of.map_or_else(
                            || "none has been read since the start".to_string(),
                            |at| format!(
                                "last read {} ({} min ago)",
                                crate::scorecard::time::format_rfc3339(at),
                                now.saturating_sub(at) / 60_000
                            )
                        ),
                        error.as_deref().map_or_else(
                            || "said no error".to_string(),
                            |error| format!("failed: {error}")
                        )
                    ),
                    subject,
                    evidence: json!({
                        "group": name, "as_of_ms": as_of, "age_ms": group["age_ms"],
                        "every_ms": group["every_ms"], "stale_ms": group["stale_ms"],
                        "last_error": error, "reading_ms": now,
                    }),
                    notice: false,
                });
            } else {
                for key in open {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "group": name, "state": "fresh",
                            "as_of_ms": group["as_of_ms"], "reading_ms": now,
                        }),
                    });
                }
            }
        }
        let present: std::collections::BTreeSet<String> = groups
            .iter()
            .filter_map(|group| group["group"].as_str())
            .map(|name| format!("core lines {name}"))
            .collect();
        for (key, row) in &self.known {
            if row.open() && row.kind == STALE_KIND && !present.contains(&row.subject) {
                out.push(Event::Clear {
                    key: key.clone(),
                    evidence: json!({
                        "group": row.subject.strip_prefix("core lines ").unwrap_or(&row.subject),
                        "state": "gone", "reading_ms": now,
                    }),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Event, Monitor, Settings};
    use super::KIND;
    use serde_json::{Value, json};

    const RAISE: i64 = 7_200_000;
    const CLEAR: i64 = 3_600_000;
    const GIB: i64 = 1_073_741_824;

    fn monitor() -> Monitor {
        let (settings, _) = Settings::from_env();
        Monitor::with(Settings {
            guardrail_raise_ms: RAISE,
            guardrail_clear_ms: CLEAR,
            ..settings
        })
    }

    fn answer(state: &str, value: &Value) -> Value {
        json!({
            "lines": [{"line": "storage", "north_star": {"key": "storage.days_left", "name": "Days", "unit": "days", "value": 30, "range": null, "state": "no_range"},
                       "guardrails": [{"key": "storage.free_bytes", "name": "Free disk", "unit": "bytes", "value": value, "range": {"min": 42_949_672_960_i64}, "state": state}]}],
            "diagnostics": [{"key": "storage.unowned_scratch_bytes", "name": "Scratch", "unit": "bytes", "value": 9 * GIB, "range": {"max": GIB}, "state": "out"}]
        })
    }

    #[test]
    fn guardrail_hold_raise_reset_and_unlined_diagnostic_contract() {
        let mut m = monitor();
        let mut read = |at: i64, state: &str, val: &Value| {
            let (mut out, mut lines) = (Vec::new(), Vec::new());
            m.guardrail_events(at, Ok(answer(state, val)), &mut out, &mut lines);
            out
        };
        assert!(read(1_000, "out", &json!(2 * GIB)).is_empty());
        assert!(
            read(1_000 + RAISE - 1, "in", &json!(50 * GIB)).is_empty(),
            "in-range resets hold"
        );
        assert!(read(1_000 + RAISE, "out", &json!(2 * GIB)).is_empty());
        let fired = read(1_000 + 2 * RAISE, "out", &json!(2 * GIB));
        assert_eq!(fired.len(), 1);
        assert!(
            matches!(&fired[0], Event::Fire { key, .. } if key.starts_with(&format!("{KIND}:storage.free_bytes:")))
        );
    }
}
