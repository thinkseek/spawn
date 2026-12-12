//! `host_fault_streak`: one mission's trailing run of consecutive
//! `task.gated` `host_fault` verdicts past the fixed backstop threshold.
//! The integrator's red-main path records each believed `MainRed` as a
//! `host_fault` verdict with evidence `main_red` and increments no mission
//! counter: plain `gate_host_faults` "counts toward no halt"
//! (`sql/schema.sql`), and `HALT_AFTER = 3` in `integrate.rs` applies only
//! to consecutive `gate_aborts` (the `mission_halted` path; rejections
//! halt nothing). Ordinary host faults instead drive doubling backoff and one
//! supervisor escalation at `HOST_FAULT_ESCALATE_AT = 2`; a base that
//! disagrees with itself alerts once at `BASE_DISAGREES_ALERT_AT = 3`.
//! The `main_red` path advances neither counter and escalates not at all,
//! so the 2026-12-01 incident accumulated 19 in a row with no alert in the
//! 24 h stream. This reading reconstructs the trailing run per mission from
//! the control stream and raises exactly one alert per run, keyed by mission
//! and the run's first event id; count growth updates it in place, and a
//! breaking verdict or a closed mission clears it. Mission level (not task
//! level) is the chosen granularity: the red source is one shared root cause
//! already named by `source_main_red`, and a red main can spin many tasks
//! across missions, so task-level alerts would storm.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{idle_words, time_text};

impl Monitor {
    /// The host-fault streak reading (`host_fault_streak`): every mission's
    /// current trailing consecutive `host_fault` gate run with its exact
    /// count and main-red/other split. A read that fails is a line; the
    /// alerts stay as they were.
    pub(super) fn read_host_fault_streaks(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        match store.alert_host_fault_streaks() {
            Ok(reading) => self.host_fault_streaks(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the host-fault streaks: {error}")),
        }
    }

    /// One reading of the streak aggregate (`{streaks: [...]}`). Runs at or
    /// above `Settings.host_fault_streak` decide; below threshold nothing is
    /// raised (the SQL returns every trailing run so the threshold stays a
    /// unit-testable Rust decision). Reconciliation mirrors
    /// `controller_events`: open alerts whose run is no longer the mission's
    /// trailing host-fault run clear; a stable run key fires once and
    /// updates in place as the count grows.
    pub(super) fn host_fault_streaks(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "host_fault_streak";
        let threshold = self.settings.host_fault_streak.max(1);
        let streaks = reading["streaks"].as_array().map_or(&[][..], Vec::as_slice);

        let mut qualified = BTreeSet::new();
        for streak in streaks {
            let Some(mission) = streak["mission"].as_i64() else {
                continue;
            };
            let count = streak["count"].as_i64().unwrap_or_default();
            if count < i64::from(threshold) {
                continue;
            }
            let first_event = streak["first_event"].as_i64().unwrap_or_default();
            let key = format!("{KIND}:{mission}:{first_event}");
            qualified.insert(key.clone());

            let evidence = streak_evidence(now, threshold, streak);
            let text = streak_text(now, streak);

            if let Some(row) = self.known.get(&key) {
                if !row.open() {
                    // Owner-judged under this run key: the verdict stands;
                    // the next run after a breaking gate gets a new key.
                    continue;
                }
                if streak_signature(&row.evidence) == streak_signature(&evidence) {
                    continue;
                }
                out.push(Event::Update {
                    key,
                    evidence,
                    text,
                });
                continue;
            }
            out.push(Event::Fire {
                key,
                kind: KIND,
                subject: format!("mission #{mission}"),
                evidence,
                text,
                notice: false,
            });
        }

        // Clear open streak alerts for runs that no longer qualify: the
        // newest gate is no longer a host_fault in the same run (a
        // breaking verdict started a new segment), the mission closed, or
        // the row vanished from the reading.
        for (key, row) in &self.known {
            if !row.open() || row.kind != KIND || qualified.contains(key) {
                continue;
            }
            out.push(Event::Clear {
                key: key.clone(),
                evidence: json!({"streak": false, "reading_ms": now}),
            });
        }
    }
}

/// The count-growth fingerprint: anything that changes the alert's text.
fn streak_signature(evidence: &Value) -> Value {
    json!({
        "mission": evidence["mission"],
        "count": evidence["count"],
        "first_event": evidence["first_event"],
        "last_event": evidence["last_event"],
        "main_reds": evidence["main_reds"],
        "other_host_faults": evidence["other_host_faults"],
        "task_ids": evidence["task_ids"],
    })
}

fn streak_evidence(now: i64, threshold: u32, streak: &Value) -> Value {
    let first_ms = streak["first_ms"].as_i64().unwrap_or(now);
    json!({
        "mission": streak["mission"],
        "count": streak["count"],
        "threshold": threshold,
        "first_event": streak["first_event"],
        "last_event": streak["last_event"],
        "first_ms": first_ms,
        "last_ms": streak["last_ms"],
        "streak_ms": now.saturating_sub(first_ms),
        "first_text_utc": time_text(first_ms),
        "main_reds": streak["main_reds"],
        "other_host_faults": streak["other_host_faults"],
        "task_ids": streak["task_ids"],
        "reading_ms": now,
    })
}

/// The one-line backstop text: mission, exact consecutive count, the
/// main-red vs other split (which cross-references `source_main_red` only
/// when the run actually contains main-red verdicts), the run's start and
/// how long it has lasted at `now`, and the number of tasks it spun. When
/// `main_reds == 0` there is no `source_main_red` alert to point at (the
/// run is plain host/database/sandbox faults), so the tail instead directs
/// the operator to the gate logs and the host-fault records.
fn streak_text(now: i64, streak: &Value) -> String {
    let mission = streak["mission"].as_i64().unwrap_or_default();
    let count = streak["count"].as_i64().unwrap_or_default();
    let main_reds = streak["main_reds"].as_i64().unwrap_or_default();
    let other = streak["other_host_faults"].as_i64().unwrap_or_default();
    let first_ms = streak["first_ms"].as_i64().unwrap_or_default();
    let task_count = streak["task_ids"].as_array().map_or(0, Vec::len);

    let breakdown = if main_reds > 0 && other > 0 {
        format!("{main_reds} on a red source main and {other} other host faults")
    } else if main_reds > 0 {
        format!("all {count} on a red source main")
    } else {
        format!("{count} host-fault verdicts")
    };
    let tasks = if task_count > 0 {
        format!(
            " across {task_count} task{}",
            if task_count == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    // The cross-reference is truthful only when the source_main_red kind
    // can actually exist for this run: main_reds > 0 means the ledger has
    // (or had) a red gate scenario. A pure other-fault run (cannot_judge,
    // database crash, sandbox fault) has no such alert.
    let pointer = if main_reds > 0 {
        "; the source_main_red alert names the red scenario and its failing tests".to_string()
    } else {
        "; no source main is red on a gate scenario — inspect the gate logs and the \
         host-fault verdict records for the underlying host or database fault"
            .to_string()
    };
    format!(
        "mission #{mission} has {count} consecutive host-fault gate verdicts ({breakdown}{tasks}) \
         since {} UTC ({}): the factory is running but no candidate can be judged{pointer}",
        time_text(first_ms),
        idle_words(now.saturating_sub(first_ms)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_splits_the_main_red_run_from_other_faults() {
        let streak = json!({
            "mission": 3, "count": 19, "first_event": 9001, "last_event": 9190,
            "first_ms": 1_733_000_000_000_i64, "last_ms": 1_733_250_200_000_i64,
            "main_reds": 19, "other_host_faults": 0,
            "task_ids": ["t1", "t2"],
        });
        let text = streak_text(1_733_250_200_000, &streak);
        assert!(
            text.contains("mission #3 has 19 consecutive host-fault gate verdicts"),
            "{text}"
        );
        assert!(text.contains("all 19 on a red source main"), "{text}");
        assert!(text.contains("across 2 tasks"), "{text}");
        assert!(text.contains("source_main_red"), "{text}");

        let mixed = json!({
            "mission": 4, "count": 5, "first_ms": 0, "last_ms": 0,
            "main_reds": 3, "other_host_faults": 2, "task_ids": [],
        });
        let mixed_text = streak_text(60_000, &mixed);
        assert!(
            mixed_text.contains("3 on a red source main and 2 other host faults"),
            "{mixed_text}"
        );
        assert!(!mixed_text.contains("across"), "{mixed_text}");
        assert!(mixed_text.contains("source_main_red"), "{mixed_text}");
    }

    #[test]
    fn the_text_without_main_reds_points_at_gate_logs_not_a_red_main_alert() {
        // R1 review B2: a pure other-host-fault run (five cannot_judge /
        // database-crash / sandbox faults) has main_reds == 0 and therefore
        // no source_main_red alert; the old text still named one, which was
        // misleading. The tail must point at the gate logs instead and must
        // not mention the red-main kind.
        let zero = json!({
            "mission": 5, "count": 5, "first_event": 9500, "last_event": 9504,
            "first_ms": 1_733_000_000_000_i64, "last_ms": 1_733_018_000_000_i64,
            "main_reds": 0, "other_host_faults": 5,
            "task_ids": ["task-1"],
        });
        let text = streak_text(1_733_018_000_000, &zero);
        assert!(
            text.contains("mission #5 has 5 consecutive host-fault gate verdicts"),
            "{text}"
        );
        assert!(
            text.contains("(5 host-fault verdicts across 1 task)"),
            "{text}"
        );
        assert!(text.contains("gate logs"), "{text}");
        assert!(text.contains("host-fault verdict records"), "{text}");
        assert!(
            !text.contains("source_main_red"),
            "no red-main alert exists for a zero-main-red run: {text}"
        );
        assert!(
            !text.contains("red scenario and its failing tests"),
            "{text}"
        );
    }
}
