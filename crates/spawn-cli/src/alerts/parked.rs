//! `task_parked`: a task the integrator's load-sensitive bound parked, open
//! until it is released, judged again or ended.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::state::{Event, Monitor};

impl Monitor {
    /// The open `task_parked` alerts the store holds, by the task each
    /// names.
    pub(super) fn seed_parked(&mut self) {
        for (key, row) in &self.known {
            if row.open()
                && row.kind == "task_parked"
                && let Some(task) = row.evidence["task"].as_i64()
            {
                self.parked.insert(task, key.clone());
            }
        }
    }

    /// At start, the tasks the mirror finds parked (each with the
    /// `task.gated` record that parked it, `parked`): an open `task_parked`
    /// whose task is not parked by its record any more (released, judged or
    /// ended while the step was down) clears, naming the reading; a task
    /// parked by a record no alert names (parked while the step was down)
    /// fires.
    pub(super) fn start_parked(&mut self, mirror: &Value, now: i64, out: &mut Vec<Event>) {
        let parked: BTreeMap<i64, (i64, &Value)> = mirror["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|task| {
                let by = &task["parked"];
                Some((
                    task["id"].as_i64()?,
                    (by["event_id"].as_i64()?, &by["record"]),
                ))
            })
            .collect();
        for (task, key) in std::mem::take(&mut self.parked) {
            match parked.get(&task) {
                Some((event_id, _)) if key == format!("task_parked:{task}:{event_id}") => {
                    self.parked.insert(task, key);
                }
                _ => out.push(Event::Clear {
                    key,
                    evidence: json!({"cause": "not_parked", "reading_ms": now}),
                }),
            }
        }
        for (task, (event_id, record)) in parked {
            let key = format!("task_parked:{task}:{event_id}");
            if !self.parked.contains_key(&task) && !self.known.contains_key(&key) {
                self.fire_parked(event_id, task, record, out);
            }
        }
    }

    /// A record about task `task` for `task_parked`: the bound's parking
    /// fires one (none while one is open for the task); its release, a
    /// later verdict but `no_room` and `stale`, or its end clears it,
    /// naming the record.
    pub(super) fn parked_record(
        &mut self,
        event_id: i64,
        task: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let kind = record["type"].as_str().unwrap_or_default();
        let verdict = record["verdict"].as_str();
        let parks = kind == "task.gated"
            && verdict == Some("host_fault")
            && record["evidence"].as_str() == Some("load_sensitive_parked");
        let clears = match kind {
            "task.released" | "task.landed" | "task.cancelled" | "task.aborted"
            | "task.over_budget" => true,
            "task.gated" => !parks && !matches!(verdict, Some("no_room" | "stale")),
            _ => false,
        };
        if clears && let Some(key) = self.parked.remove(&task) {
            let mut evidence = json!({"event_id": event_id, "record": kind});
            if kind == "task.released" {
                evidence["by"] = record["by"].clone();
                evidence["reason"] = record["reason"].clone();
            } else if kind == "task.gated" {
                evidence["verdict"] = json!(verdict);
            }
            out.push(Event::Clear { key, evidence });
        }
        if parks && !self.parked.contains_key(&task) {
            self.fire_parked(event_id, task, record, out);
        }
    }

    /// Fire `task_parked` for `task` from the record `event_id` that parked
    /// it: its pushed commit, the scenarios and each one's root-fix owner
    /// (the record's `owners`), and the command that releases it.
    fn fire_parked(&mut self, event_id: i64, task: i64, record: &Value, out: &mut Vec<Event>) {
        let key = format!("task_parked:{task}:{event_id}");
        let mission = self.tasks.get(&task).map(|known| known.mission);
        let pushed = record["pushed"].as_str().unwrap_or("?");
        let owners = record["owners"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                let scenario = entry["scenario"].as_str().unwrap_or("a scenario");
                match entry["owner"].as_str() {
                    Some(owner) => format!("{scenario} (root fix: {owner})"),
                    None => format!("{scenario} (no root-fix owner named in scenario-owners)"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let command = format!("spawn task release --id {task} --reason <why>");
        self.parked.insert(task, key.clone());
        out.push(Event::Fire {
            key,
            kind: "task_parked",
            subject: format!("task #{task}"),
            evidence: json!({
                "task": task, "mission": mission, "pushed": pushed,
                "scenarios": record["sensitive"], "owners": record["owners"],
                "event_id": event_id, "command": command,
            }),
            text: format!(
                "task #{task}{}: its pushed commit {} was load-sensitive twice: {owners}. It is \
                 not judged again until a new commit is pushed or a person releases it \
                 ({command}); the mission's other tasks go on",
                mission.map_or_else(String::new, |mission| format!(" (mission #{mission})")),
                pushed.get(..12).unwrap_or(pushed)
            ),
            notice: false,
        });
    }
}
