//! `host_fault_streak` alerts for consecutive `task.gated` `host_fault` runs per mission.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, Monitor};
use super::time::{idle_words, time_text};

impl Monitor {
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

    pub(super) fn host_fault_streaks(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "host_fault_streak";
        let threshold = self.settings.host_fault_streak.max(1);
        let mut qualified = BTreeSet::new();
        for streak in reading["streaks"].as_array().into_iter().flatten() {
            let Some(mission) = streak["mission"].as_i64() else {
                continue;
            };
            if streak["count"].as_i64().unwrap_or_default() < i64::from(threshold) {
                continue;
            }
            let first_event = streak["first_event"].as_i64().unwrap_or_default();
            let key = format!("{KIND}:{mission}:{first_event}");
            qualified.insert(key.clone());
            self.push_fire_or_update(
                Event::fire(
                    key,
                    KIND,
                    format!("mission #{mission}"),
                    streak_evidence(now, threshold, streak),
                    streak_text(now, streak),
                ),
                |a, b| streak_signature(a) == streak_signature(b),
                out,
            );
        }
        for (key, row) in &self.known {
            if row.open() && row.kind == KIND && !qualified.contains(key) {
                out.push(Event::clear(
                    key.clone(),
                    json!({"streak": false, "reading_ms": now}),
                ));
            }
        }
    }
}

fn streak_signature(ev: &Value) -> Value {
    json!({
        "mission": ev["mission"], "count": ev["count"], "first_event": ev["first_event"],
        "last_event": ev["last_event"], "main_reds": ev["main_reds"],
        "other_host_faults": ev["other_host_faults"], "task_ids": ev["task_ids"],
    })
}

fn streak_evidence(now: i64, threshold: u32, s: &Value) -> Value {
    let first_ms = s["first_ms"].as_i64().unwrap_or(now);
    json!({
        "mission": s["mission"], "count": s["count"], "threshold": threshold,
        "first_event": s["first_event"], "last_event": s["last_event"],
        "first_ms": first_ms, "last_ms": s["last_ms"],
        "streak_ms": now.saturating_sub(first_ms), "first_text_utc": time_text(first_ms),
        "main_reds": s["main_reds"], "other_host_faults": s["other_host_faults"],
        "task_ids": s["task_ids"], "reading_ms": now,
    })
}

fn streak_text(now: i64, s: &Value) -> String {
    let mission = s["mission"].as_i64().unwrap_or_default();
    let count = s["count"].as_i64().unwrap_or_default();
    let main_reds = s["main_reds"].as_i64().unwrap_or_default();
    let other = s["other_host_faults"].as_i64().unwrap_or_default();
    let first_ms = s["first_ms"].as_i64().unwrap_or_default();
    let task_count = s["task_ids"].as_array().map_or(0, Vec::len);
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
    let pointer = if main_reds > 0 {
        "; the source_main_red alert names the red scenario and its failing tests"
    } else {
        "; no source main is red on a gate scenario — inspect the gate logs and the \
         host-fault verdict records for the underlying host or database fault"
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
