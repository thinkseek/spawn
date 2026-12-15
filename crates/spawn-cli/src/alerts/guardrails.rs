//! `guardrail_out_of_range` and `core_lines_stale` alerts from background Core lines readings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::TryRecvError;

use serde_json::{Value, json};

use super::{Event, Monitor};
use crate::core_lines_sample::Reading as Pending;
use crate::serve::core_lines::Parts;

pub(super) const READ_LIMIT_MS: i64 = crate::core_lines_sample::READ_LIMIT_MS;
type Timed = (Value, Parts);
pub(super) const POLL_MS: i64 = 250;
pub(super) const KIND: &str = "guardrail_out_of_range";
pub(super) const STALE_KIND: &str = "core_lines_stale";

#[derive(Default)]
pub(super) struct Reads {
    reading: Option<(Pending<Timed>, i64, std::time::Instant)>,
    abandoned: Option<Pending<Timed>>,
    poll_ms: Option<i64>,
}

impl Reads {
    pub(super) fn in_flight(&self) -> bool {
        self.reading.is_some()
    }

    pub(super) fn poll_ms(&self) -> Option<i64> {
        self.reading.as_ref().and(self.poll_ms)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Reading {
    line: String,
    key: String,
    name: String,
    unit: String,
    value: Value,
    range: Value,
    state: String,
    stale: bool,
}

fn figures(answer: &Value) -> Vec<Reading> {
    let reading = |line: &str, f: &Value| {
        Some(Reading {
            line: line.to_string(),
            key: f["key"].as_str()?.to_string(),
            name: f["name"].as_str().unwrap_or_default().to_string(),
            unit: f["unit"].as_str().unwrap_or_default().to_string(),
            value: f["value"].clone(),
            range: f["range"].clone(),
            state: f["state"].as_str().unwrap_or_default().to_string(),
            stale: f["stale"] == true,
        })
    };
    let mut out: Vec<Reading> = answer["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|line| {
            let name = line["line"].as_str().unwrap_or_default();
            std::iter::once(&line["north_star"])
                .chain(line["guardrails"].as_array().into_iter().flatten())
                .filter_map(|f| reading(name, f))
                .collect::<Vec<_>>()
        })
        .collect();
    for list in ["alert_figures", "diagnostics"] {
        for f in answer[list].as_array().into_iter().flatten() {
            if let Some(line) = f["line"].as_str() {
                out.extend(reading(line, f));
            }
        }
    }
    out
}

fn words(unit: &str, value: &Value) -> String {
    let Some(n) = value.as_f64() else {
        return "no value".to_string();
    };
    match unit {
        "bytes" | "bytes_per_day" => {
            let size = if (0.0..1.8e19).contains(&n) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let bytes = n as u64;
                super::storage_rules::size_text(bytes)
            } else {
                format!("{n} bytes")
            };
            if unit == "bytes_per_day" {
                format!("{size} a day")
            } else {
                size
            }
        }
        "days" => format!("{n:.0} days"),
        "ratio" => format!("{n:.1}×"),
        "ms" => {
            let m = (n / 60_000.0).round();
            if m < 60.0 {
                format!("{m:.0} min")
            } else {
                format!("{:.0} h {:.0} min", (m / 60.0).floor(), m % 60.0)
            }
        }
        "share" => format!("{:.1}%", n * 100.0),
        "usd" => format!("${n:.2}"),
        _ => format!("{n}"),
    }
}

fn range_words(unit: &str, range: &Value) -> String {
    match (range.get("min"), range.get("max")) {
        (Some(min), Some(max)) => format!("between {} and {}", words(unit, min), words(unit, max)),
        (Some(min), None) => format!("{} or more", words(unit, min)),
        (None, Some(max)) => format!("{} or less", words(unit, max)),
        (None, None) => "no range set".to_string(),
    }
}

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

fn read_line(
    computed: Option<std::time::Duration>,
    observed: std::time::Duration,
    parts: &Parts,
) -> String {
    let compute_ms = computed.map_or_else(|| "none".to_string(), |d| d.as_millis().to_string());
    format!(
        "alerts: core lines read: compute_ms={compute_ms} observed_ms={} {}",
        observed.as_millis(),
        parts.text()
    )
}

fn bounds(range: &Value) -> Option<(Option<f64>, Option<f64>)> {
    let b = (
        range.get("min").and_then(Value::as_f64),
        range.get("max").and_then(Value::as_f64),
    );
    (b != (None, None)).then_some(b)
}

fn within((min, max): (Option<f64>, Option<f64>), value: f64) -> bool {
    min.is_none_or(|m| value >= m) && max.is_none_or(|m| value <= m)
}

fn sampled(samples: &Value, key: &str, now: i64) -> Vec<(i64, Option<f64>)> {
    let mut list: Vec<(i64, Option<f64>)> = samples
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let at = s["at_ms"].as_i64()?;
            (at <= now).then(|| (at, s["values"][key].as_f64()))
        })
        .collect();
    list.sort_by_key(|(at, _)| *at);
    list
}

pub(super) fn out_since(
    samples: &Value,
    key: &str,
    range: &Value,
    now: i64,
    period_ms: i64,
) -> Option<i64> {
    let b = bounds(range)?;
    let gap = period_ms.saturating_mul(2);
    let (mut reached, mut since) = (now, None);
    for (at, value) in sampled(samples, key, now).into_iter().rev() {
        if reached.saturating_sub(at) > gap {
            break;
        }
        match value {
            Some(v) if !within(b, v) => {
                since = Some(at);
                reached = at;
            }
            _ => break,
        }
    }
    since
}

fn back_after(samples: &Value, key: &str, range: &Value, after: i64) -> bool {
    let Some(b) = bounds(range) else {
        return false;
    };
    sampled(samples, key, i64::MAX)
        .into_iter()
        .any(|(at, v)| at > after && v.is_some_and(|v| within(b, v)))
}

impl Monitor {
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

    pub(super) fn seed_judged(&mut self, rows: &Value) {
        let mut newest: BTreeMap<String, (i64, Option<i64>)> = BTreeMap::new();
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

    pub(super) fn judged_stretch(&mut self, subject: &str, evidence: &Value) {
        let figure = figure_of(subject, evidence);
        let Some(since) = evidence["out_since_ms"].as_i64() else {
            return;
        };
        if self
            .guardrail_in
            .get(&figure)
            .is_none_or(|back| *back <= since)
        {
            self.guardrail_judged.insert(figure, since);
        }
    }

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
        reads.reading = Some((start(), now, std::time::Instant::now()));
        reads.poll_ms = Some(now.saturating_add(POLL_MS));
    }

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
        let parts = reading.as_ref().map(|(_, p)| *p).unwrap_or_default();
        lines.push(read_line(pending.computed(), begun.elapsed(), &parts));
        self.guardrail_events(now, reading.map(|(answer, _)| answer), out, lines);
    }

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
                continue;
            }
            let subject = format!("guardrail {}", figure.key);
            let open = self.open_keys(KIND, &subject);
            if figure.state == "out" {
                self.guardrail_back.remove(&figure.key);
                let since = self.out_since_of(figure, now, seeding.as_ref());
                let key = format!("{KIND}:{}:{since}", figure.key);
                if open.is_empty()
                    && !self.known.contains_key(&key)
                    && now.saturating_sub(since) >= self.settings.guardrail_raise_ms
                {
                    let line = figure.line.clone();
                    out.push(Event::fire(
                        key,
                        KIND,
                        subject,
                        json!({
                            "line": line, "key": figure.key, "name": figure.name,
                            "value": figure.value, "range": figure.range,
                            "out_since_ms": since, "reading_ms": now,
                        }),
                        format!(
                            "guardrail out of range: {line}'s {} is {}, out of its range ({}) \
                             since {}",
                            figure.name,
                            words(&figure.unit, &figure.value),
                            range_words(&figure.unit, &figure.range),
                            crate::scorecard::time::format_rfc3339(since)
                        ),
                    ));
                }
            } else {
                self.guardrail_out.remove(&figure.key);
                if figure.state == "in" {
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
                    Self::clear_keys(
                        open,
                        &json!({
                            "key": figure.key, "state": figure.state,
                            "value": figure.value, "range": figure.range, "reading_ms": now,
                        }),
                        out,
                    );
                }
            }
        }
        let present: BTreeSet<&str> = figures.iter().map(|f| f.key.as_str()).collect();
        let gone: Vec<(String, String)> = self
            .known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == KIND)
            .map(|(k, r)| (k.clone(), figure_of(&r.subject, &r.evidence)))
            .filter(|(_, fig)| !present.contains(fig.as_str()))
            .collect();
        for (key, figure) in gone {
            self.guardrail_out.remove(&figure);
            self.guardrail_back.remove(&figure);
            out.push(Event::clear(
                key,
                json!({"key": figure, "state": "gone", "reading_ms": now}),
            ));
        }
        self.stale_events(now, &answer, out);
    }

    fn out_since_of(&mut self, figure: &Reading, now: i64, seeding: Option<&(Value, i64)>) -> i64 {
        if let Some(&since) = self.guardrail_judged.get(&figure.key) {
            self.guardrail_out.insert(figure.key.clone(), since);
            return since;
        }
        if let Some(&since) = self.guardrail_out.get(&figure.key) {
            return since;
        }
        let since = seeding
            .and_then(|(s, period)| out_since(s, &figure.key, &figure.range, now, *period))
            .unwrap_or(now);
        self.guardrail_out.insert(figure.key.clone(), since);
        since
    }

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
                .find(|f| &f.key == key)
                .is_some_and(|f| back_after(&samples, key, &f.range, *since))
        });
        Some((samples, period))
    }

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
                out.push(Event::fire(
                    key,
                    STALE_KIND,
                    subject,
                    json!({
                        "group": name, "as_of_ms": as_of, "age_ms": group["age_ms"],
                        "every_ms": group["every_ms"], "stale_ms": group["stale_ms"],
                        "last_error": error, "reading_ms": now,
                    }),
                    format!(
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
                            |e| format!("failed: {e}")
                        )
                    ),
                ));
            } else {
                Self::clear_keys(
                    open,
                    &json!({
                        "group": name, "state": "fresh",
                        "as_of_ms": group["as_of_ms"], "reading_ms": now,
                    }),
                    out,
                );
            }
        }
        let present: BTreeSet<String> = groups
            .iter()
            .filter_map(|g| g["group"].as_str())
            .map(|n| format!("core lines {n}"))
            .collect();
        for (key, row) in &self.known {
            if row.open() && row.kind == STALE_KIND && !present.contains(&row.subject) {
                out.push(Event::clear(
                    key.clone(),
                    json!({
                        "group": row.subject.strip_prefix("core lines ").unwrap_or(&row.subject),
                        "state": "gone", "reading_ms": now,
                    }),
                ));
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
