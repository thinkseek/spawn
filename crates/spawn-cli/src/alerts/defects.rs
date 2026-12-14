//! `validator_defect` alert tracking for task gates and owner landings.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Defect, Event, Mission, Monitor};

fn passed_names(record: &Value) -> Vec<String> {
    let mut passed = names(&record["passed"]);
    passed.extend(names(&record["reused"]));
    passed
}

pub(super) fn names(list: &Value) -> Vec<String> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

impl Monitor {
    pub(super) fn seed_defects(&mut self) {
        for (key, row) in &self.known {
            if !row.open() || row.kind != "validator_defect" {
                continue;
            }
            let Some(scenario) = row.evidence["scenario"].as_str() else {
                continue;
            };
            let missions: Vec<i64> = match row.evidence["missions"].as_array() {
                Some(list) => list.iter().filter_map(Value::as_i64).collect(),
                None => row.evidence["mission"].as_i64().into_iter().collect(),
            };
            self.defects.push(Defect {
                key: key.clone(),
                owner: row.evidence["owner"].as_bool().unwrap_or(false),
                source: row.evidence["source"].as_str().map(str::to_string),
                scenario: scenario.to_string(),
                missions,
            });
        }
        self.defects.sort_by(|a, b| a.key.cmp(&b.key));
    }

    fn clear_defects(
        &mut self,
        out: &mut Vec<Event>,
        mut clears: impl FnMut(&Defect) -> Option<Value>,
    ) {
        let mut kept = Vec::with_capacity(self.defects.len());
        for defect in std::mem::take(&mut self.defects) {
            match clears(&defect) {
                Some(evidence) => out.push(Event::clear(defect.key, evidence)),
                None => kept.push(defect),
            }
        }
        self.defects = kept;
    }

    pub(super) fn owner_landing(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let moved: Vec<i64> = record["missions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        let source = record["source"].as_str().map(str::to_string);
        let passed = passed_names(record);
        let quarantined = names(&record["quarantined"]);
        self.clear_defects(out, |defect| {
            if defect.source.is_some()
                && defect.source == source
                && passed.contains(&defect.scenario)
            {
                return Some(json!({
                    "cause": "passed", "event_id": event_id,
                    "record": "source.moved", "scenario": defect.scenario,
                }));
            }
            (quarantined.contains(&defect.scenario)
                && defect.missions.iter().any(|m| moved.contains(m)))
            .then(|| {
                json!({
                    "cause": "quarantined", "event_id": event_id,
                    "record": "source.moved", "quarantined": defect.scenario,
                })
            })
        });
        let Some(source) = source else {
            return;
        };
        let mut missions: Vec<i64> = moved
            .into_iter()
            .filter(|m| !self.missions.get(m).is_some_and(Mission::closed))
            .collect();
        missions.sort_unstable();
        missions.dedup();
        if missions.is_empty() {
            return;
        }
        let request = record["request"].as_i64();
        let named = missions
            .iter()
            .map(|m| format!("mission #{m}"))
            .collect::<Vec<_>>()
            .join(", ");
        for scenario in names(&record["validator_defects"]) {
            if self.defects.iter().any(|d| {
                d.owner && d.source.as_deref() == Some(source.as_str()) && d.scenario == scenario
            }) {
                continue;
            }
            let key = format!("validator_defect:{source}:{scenario}:{event_id}");
            if self.known.contains_key(&key) {
                continue;
            }
            self.defects.push(Defect {
                key: key.clone(),
                owner: true,
                source: Some(source.clone()),
                scenario: scenario.clone(),
                missions: missions.clone(),
            });
            out.push(Event::fire(
                key,
                "validator_defect",
                format!("{source} ({named})"),
                json!({
                    "source": source, "scenario": scenario, "owner": true,
                    "missions": missions, "request": request, "event_id": event_id,
                    "to": record["to"],
                }),
                format!(
                    "{named}: the owner's landing (request #{}) on {source} was accepted \
                     without {scenario}, which failed on main too: until it passes again, \
                     nothing checks what it checks. It clears once a gate passes it, it \
                     leaves the gate directory, or these missions are closed",
                    request.unwrap_or_default()
                ),
            ));
        }
    }

    pub(super) fn task_defects(
        &mut self,
        event_id: i64,
        task: i64,
        mission: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let quarantined = names(&record["quarantined"]);
        let passed = passed_names(record);
        let present = record["scenario_names"]
            .as_array()
            .map(|_| names(&record["scenario_names"]));
        let judged = matches!(record["verdict"].as_str(), Some("accepted" | "rejected"));
        self.clear_defects(out, |defect| {
            if !defect.missions.contains(&mission) {
                return None;
            }
            let (cause, key, val) = if quarantined.contains(&defect.scenario) {
                ("quarantined", "quarantined", json!(defect.scenario))
            } else if passed.contains(&defect.scenario) {
                ("passed", "scenario", json!(defect.scenario))
            } else if present
                .as_ref()
                .is_some_and(|p| !p.contains(&defect.scenario))
            {
                ("gone", "scenario", json!(defect.scenario))
            } else if judged && !defect.owner {
                ("judged", "verdict", record["verdict"].clone())
            } else {
                return None;
            };
            let mut ev = json!({
                "event_id": event_id, "record": "task.gated", "task": task, "cause": cause,
            });
            ev[key] = val;
            Some(ev)
        });
        if record["verdict"].as_str() != Some("host_fault")
            || record["evidence"].as_str() != Some("validator_defect")
        {
            return;
        }
        for scenario in names(&record["validator_defects"]) {
            if self
                .defects
                .iter()
                .any(|d| !d.owner && d.scenario == scenario && d.missions == [mission])
            {
                continue;
            }
            let key = format!("validator_defect:{mission}:{scenario}:{event_id}");
            self.defects.push(Defect {
                key: key.clone(),
                owner: false,
                source: None,
                scenario: scenario.clone(),
                missions: vec![mission],
            });
            out.push(Event::fire(
                key,
                "validator_defect",
                format!("mission #{mission}"),
                json!({
                    "mission": mission, "missions": [mission], "scenario": scenario,
                    "owner": false, "task": task, "event_id": event_id,
                }),
                format!(
                    "mission #{mission}: {scenario} fails on the base too (task #{task}'s gate): \
                     no task's candidate that fails it gets a verdict until it is fixed or \
                     quarantined"
                ),
            ));
        }
    }

    pub(super) fn closed_defects(
        &mut self,
        closing: Option<(i64, i64)>,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        let missions = &self.missions;
        let known = &self.known;
        let all_closed = |d: &Defect| {
            !d.missions.is_empty()
                && d.missions
                    .iter()
                    .all(|m| missions.get(m).is_some_and(Mission::closed))
        };
        let mut kept = Vec::with_capacity(self.defects.len());
        for defect in std::mem::take(&mut self.defects) {
            let evidence = match closing {
                Some((mission, event_id)) => (defect.missions.contains(&mission)
                    && all_closed(&defect))
                .then(
                    || json!({"cause": "closed", "event_id": event_id, "record": "mission.closed"}),
                ),
                None if all_closed(&defect) => {
                    let fired = known
                        .get(&defect.key)
                        .and_then(|r| r.evidence["event_id"].as_i64());
                    let last = defect
                        .missions
                        .iter()
                        .filter_map(|m| missions.get(m).and_then(|r| r.closed_event))
                        .max();
                    Some(match (last, fired) {
                        (Some(last), Some(fired)) if last > fired => {
                            json!({"cause": "closed", "event_id": last, "record": "mission.closed"})
                        }
                        (last, _) => {
                            json!({"cause": "closed", "closed_event_id": last, "reading_ms": now})
                        }
                    })
                }
                None => None,
            };
            match evidence {
                Some(ev) => out.push(Event::clear(defect.key, ev)),
                None => kept.push(defect),
            }
        }
        self.defects = kept;
    }

    pub(super) fn read_defect_gates(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        if self.defects.is_empty() {
            return;
        }
        let listed = match store.alert_mission_gates() {
            Ok(listed) => listed,
            Err(error) => {
                lines.push(format!("alerts: mission gates: {error}"));
                return;
            }
        };
        let gates: Vec<(i64, Option<String>, Option<String>)> = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some((
                    e["mission"].as_i64()?,
                    e["gate"].as_str().map(str::to_string),
                    e["source"].as_str().map(str::to_string),
                ))
            })
            .collect();
        self.gone_defects(
            &gates,
            |p| Path::new(p).is_dir(),
            |p| Path::new(p).exists(),
            now,
            out,
        );
    }

    pub(super) fn gone_defects(
        &mut self,
        gates: &[(i64, Option<String>, Option<String>)],
        is_dir: impl Fn(&str) -> bool,
        exists: impl Fn(&str) -> bool,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        self.clear_defects(out, |defect| {
            let sources: BTreeSet<String> = match &defect.source {
                Some(s) => BTreeSet::from([s.clone()]),
                None => defect
                    .missions
                    .iter()
                    .filter_map(|m| {
                        gates
                            .iter()
                            .find(|(id, _, _)| id == m)
                            .and_then(|(_, _, src)| src.clone())
                    })
                    .collect(),
            };
            let dirs: BTreeSet<&str> = gates
                .iter()
                .filter(|(_, _, s)| s.as_ref().is_some_and(|s| sources.contains(s)))
                .filter_map(|(_, gate, _)| gate.as_deref())
                .collect();
            if dirs.is_empty() || !dirs.iter().all(|dir| is_dir(dir)) {
                return None;
            }
            let held = dirs
                .iter()
                .any(|dir| exists(&Path::new(dir).join(&defect.scenario).to_string_lossy()));
            (!held).then(|| {
                json!({"cause": "gone", "reading_ms": now, "gates": dirs.iter().collect::<Vec<_>>()})
            })
        });
    }
}
