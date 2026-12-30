//! Read-time notice folding (`superseded_by`) for `task_state` and `mission_state` notices.

use serde_json::Value;
use spawn_postgres::PostgresStore;
use spawn_postgres::gc::{
    DEFAULT_MAX_NOTICE_ROWS, DEFAULT_MAX_ROW_DELETES, DEFAULT_NOTICE_RETENTION_MS,
};

use super::state::Monitor;

const FOLDED: [&str; 2] = ["task_state", "mission_state"];
pub(super) const NOTICE_PRUNE_INTERVAL_MS: i64 = 3_600_000;
const PROTECTED_ANCHOR_KINDS: [&str; 2] = ["source_main_synced", "source_main_advanced"];

impl Monitor {
    pub(super) fn sweep_notices(
        &mut self,
        store: &PostgresStore,
        now: i64,
        lines: &mut Vec<String>,
    ) {
        self.notice_prune_due_ms = now.saturating_add(NOTICE_PRUNE_INTERVAL_MS);
        match store.prune_alert_notices(
            true,
            DEFAULT_NOTICE_RETENTION_MS,
            DEFAULT_MAX_NOTICE_ROWS,
            DEFAULT_MAX_ROW_DELETES,
        ) {
            Ok(outcome) => {
                if outcome.pruned_notices > 0 {
                    lines.push(format!(
                        "alerts: pruned {} historical notices ({} remaining)",
                        outcome.pruned_notices, outcome.remaining_notices
                    ));
                    let cutoff = outcome.cutoff_ms;
                    self.known.retain(|_, row| {
                        row.state != "notice"
                            || row.fired_at_ms >= cutoff
                            || PROTECTED_ANCHOR_KINDS.contains(&row.kind.as_str())
                    });
                }
            }
            Err(error) => {
                lines.push(format!("alerts: notice retention sweep failed: {error}"));
            }
        }
    }
}

fn folded(row: &Value) -> Option<(&str, &str, i64)> {
    if row.get("state").and_then(Value::as_str) != Some("notice") {
        return None;
    }
    let kind = row.get("kind").and_then(Value::as_str)?;
    if !FOLDED.contains(&kind) {
        return None;
    }
    let mut parts = row.get("key").and_then(Value::as_str)?.split(':');
    let (Some(key_kind), Some(subject), Some(event), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    if key_kind != kind || subject.is_empty() {
        return None;
    }
    Some((kind, subject, event.parse::<i64>().ok()?))
}

pub(super) fn fold(rows: &mut Value) {
    let Some(array) = rows.as_array_mut() else {
        return;
    };
    let mut notices: Vec<(String, String, i64, usize)> = array
        .iter()
        .enumerate()
        .filter_map(|(i, row)| folded(row).map(|(k, s, ev)| (k.to_string(), s.to_string(), ev, i)))
        .collect();
    notices.sort();
    for pair in notices.windows(2) {
        let (earlier, next) = (&pair[0], &pair[1]);
        if earlier.0 == next.0 && earlier.1 == next.1 && earlier.2 < next.2 {
            let key = array[next.3].get("key").cloned().unwrap_or(Value::Null);
            if let Some(row) = array[earlier.3].as_object_mut() {
                row.insert("superseded_by".to_string(), key);
            }
        }
    }
}

pub(super) fn current(rows: &[Value]) -> Vec<(&Value, usize)> {
    fn key(row: &Value) -> Option<&str> {
        row.get("key").and_then(Value::as_str)
    }
    let notices: Vec<&Value> = rows
        .iter()
        .filter(|r| r.get("state").and_then(Value::as_str) == Some("notice"))
        .collect();
    let next = |row: &Value| -> Option<usize> {
        let wanted = row.get("superseded_by").and_then(Value::as_str)?;
        notices.iter().position(|other| key(other) == Some(wanted))
    };
    let mut earlier = vec![0_usize; notices.len()];
    for (start, row) in notices.iter().enumerate() {
        let mut at = start;
        let mut seen = vec![key(row)];
        while let Some(step) = next(notices[at]) {
            let step_key = key(notices[step]);
            if seen.contains(&step_key) {
                break;
            }
            seen.push(step_key);
            at = step;
        }
        if at != start {
            earlier[at] += 1;
        }
    }
    notices
        .iter()
        .enumerate()
        .filter(|(_, row)| next(row).is_none())
        .map(|(i, row)| (*row, earlier[i]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{current, fold};
    use serde_json::{Value, json};

    fn row(key: &str, kind: &str, state: &str) -> Value {
        json!({"key": key, "kind": kind, "subject": "s", "state": state})
    }

    fn superseded(rows: &Value) -> Vec<(String, Option<String>)> {
        rows.as_array()
            .expect("an array")
            .iter()
            .map(|row| {
                (
                    row["key"].as_str().expect("a key").to_string(),
                    row.get("superseded_by")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                )
            })
            .collect()
    }

    #[test]
    fn a_notice_is_superseded_by_its_subjects_next_one() {
        let mut rows = json!([
            row("task_state:7:101", "task_state", "notice"),
            row("memory_low:1", "memory_low", "open"),
            row("task_state:7:12", "task_state", "notice"),
            row("mission_state:4:20", "mission_state", "notice"),
            row("task_state:8:15", "task_state", "notice"),
            row("task_state:7:9", "task_state", "notice"),
            row("task_state:7:30", "task_state", "cleared"),
            row("mission_state:4:21", "mission_state", "notice"),
            row("memory_low:7:5", "memory_low", "notice"),
            row("task_state:7:x", "task_state", "notice"),
            row("task_state:7", "task_state", "notice"),
            row("mission_state:7:200", "mission_state", "notice"),
        ]);
        let before: Vec<String> = superseded(&rows).into_iter().map(|(key, _)| key).collect();
        fold(&mut rows);
        let some = |key: &str| Some(key.to_string());
        assert_eq!(
            superseded(&rows),
            [
                ("task_state:7:101".to_string(), None),
                ("memory_low:1".to_string(), None),
                ("task_state:7:12".to_string(), some("task_state:7:101")),
                ("mission_state:4:20".to_string(), some("mission_state:4:21")),
                ("task_state:8:15".to_string(), None),
                ("task_state:7:9".to_string(), some("task_state:7:12")),
                ("task_state:7:30".to_string(), None),
                ("mission_state:4:21".to_string(), None),
                ("memory_low:7:5".to_string(), None),
                ("task_state:7:x".to_string(), None),
                ("task_state:7".to_string(), None),
                ("mission_state:7:200".to_string(), None),
            ]
        );
        let after: Vec<String> = superseded(&rows).into_iter().map(|(key, _)| key).collect();
        assert_eq!(before, after, "every row stays, in its order");

        let mut empty = json!([]);
        fold(&mut empty);
        assert_eq!(empty, json!([]));
    }

    fn notice(key: &str, state: &str, superseded_by: Option<&str>) -> Value {
        let mut row = json!({"key": key, "kind": key.split(':').next(), "state": state});
        if let Some(next) = superseded_by {
            row["superseded_by"] = json!(next);
        }
        row
    }

    #[test]
    fn each_subjects_newest_notice_is_current_with_how_many_came_before() {
        let rows = [
            notice("task_state:7:10", "notice", Some("task_state:7:11")),
            notice("memory_low:1", "open", None),
            notice("task_state:7:12", "notice", None),
            notice("task_state:8:15", "notice", None),
            notice("task_state:7:11", "notice", Some("task_state:7:12")),
            notice("mission_state:4:20", "notice", Some("mission_state:4:99")),
            notice("task_state:9:1", "cleared", None),
            notice("task_state:5:1", "notice", Some("task_state:5:2")),
            notice("task_state:5:2", "notice", Some("task_state:5:1")),
        ];
        let got: Vec<(&str, usize)> = current(&rows)
            .into_iter()
            .map(|(row, earlier)| (row["key"].as_str().expect("a key"), earlier))
            .collect();
        assert_eq!(
            got,
            [
                ("task_state:7:12", 2),
                ("task_state:8:15", 0),
                ("mission_state:4:20", 0),
            ]
        );
        assert!(current(&[]).is_empty());
        assert!(current(&[notice("memory_low:1", "open", None)]).is_empty());
    }
}
