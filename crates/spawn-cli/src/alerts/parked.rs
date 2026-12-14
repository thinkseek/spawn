//! `task_parked` alerts for tasks parked by the load-sensitive gate bound.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::state::{Event, Monitor};

impl Monitor {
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

    pub(super) fn start_parked(&mut self, mirror: &Value, now: i64, out: &mut Vec<Event>) {
        let parked: BTreeMap<i64, (i64, &Value)> = mirror["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let by = &t["parked"];
                Some((t["id"].as_i64()?, (by["event_id"].as_i64()?, &by["record"])))
            })
            .collect();
        for (task, key) in std::mem::take(&mut self.parked) {
            match parked.get(&task) {
                Some((ev, _)) if key == format!("task_parked:{task}:{ev}") => {
                    self.parked.insert(task, key);
                }
                _ => out.push(Event::clear(
                    key,
                    json!({"cause": "not_parked", "reading_ms": now}),
                )),
            }
        }
        for (task, (ev, record)) in parked {
            let key = format!("task_parked:{task}:{ev}");
            if !self.parked.contains_key(&task) && !self.known.contains_key(&key) {
                self.fire_parked(ev, task, record, out);
            }
        }
    }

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
            out.push(Event::clear(key, evidence));
        }
        if parks && !self.parked.contains_key(&task) {
            self.fire_parked(event_id, task, record, out);
        }
    }

    fn fire_parked(&mut self, event_id: i64, task: i64, record: &Value, out: &mut Vec<Event>) {
        let key = format!("task_parked:{task}:{event_id}");
        let mission = self.tasks.get(&task).map(|t| t.mission);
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
        out.push(Event::fire(
            key,
            "task_parked",
            format!("task #{task}"),
            json!({
                "task": task, "mission": mission, "pushed": pushed,
                "scenarios": record["sensitive"], "owners": record["owners"],
                "event_id": event_id, "command": command,
            }),
            format!(
                "task #{task}{}: its pushed commit {} was load-sensitive twice: {owners}. It is \
                 not judged again until a new commit is pushed or a person releases it \
                 ({command}); the mission's other tasks go on",
                mission.map_or_else(String::new, |m| format!(" (mission #{m})")),
                pushed.get(..12).unwrap_or(pushed)
            ),
        ));
    }
}
