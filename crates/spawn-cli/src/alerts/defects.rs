//! `validator_defect`: a validator that fails on the base too, from a task's
//! gate or an owner's landing, and the records and readings that clear it.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Defect, Event, Mission, Monitor};

/// The scenarios a gate's verdict says passed in it: run on the candidate
/// and passed (`passed`), or taken from the base's cache as solved
/// (`reused`).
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
    /// The open `validator_defect` alerts the store holds: a task's names
    /// its `mission`; an owner's its `source` and `missions` (one before
    /// objective 056 its `mission` alone, and no source).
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
        self.defects.sort_by(|left, right| left.key.cmp(&right.key));
    }

    /// Take the open defects `clears` decides, each with the evidence of its
    /// clearing.
    fn clear_defects(
        &mut self,
        out: &mut Vec<Event>,
        mut clears: impl FnMut(&Defect) -> Option<Value>,
    ) {
        let mut kept = Vec::with_capacity(self.defects.len());
        for defect in std::mem::take(&mut self.defects) {
            match clears(&defect) {
                Some(evidence) => out.push(Event::Clear {
                    key: defect.key,
                    evidence,
                }),
                None => kept.push(defect),
            }
        }
        self.defects = kept;
    }

    /// `validator_defect` from an owner's accepted landing that the gate
    /// judged without a validator failing on the base too (its
    /// `validator_defects`): one per source and scenario, naming the
    /// missions the move names that are not closed (none open: none fires;
    /// one already open for the source and scenario: nothing new). The
    /// move clears its source's alerts for a scenario it lists in `passed`
    /// or `reused`, and the moved missions' for one it names `quarantined`.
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
                return Some(json!({"cause": "passed", "event_id": event_id,
                                   "record": "source.moved", "scenario": defect.scenario}));
            }
            (quarantined.contains(&defect.scenario)
                && defect
                    .missions
                    .iter()
                    .any(|mission| moved.contains(mission)))
            .then(|| {
                json!({"cause": "quarantined", "event_id": event_id,
                       "record": "source.moved", "quarantined": defect.scenario})
            })
        });
        let Some(source) = source else {
            return;
        };
        let mut missions: Vec<i64> = moved
            .iter()
            .copied()
            .filter(|mission| !self.missions.get(mission).is_some_and(Mission::closed))
            .collect();
        missions.sort_unstable();
        missions.dedup();
        if missions.is_empty() {
            return;
        }
        let request = record["request"].as_i64();
        let named = missions
            .iter()
            .map(|mission| format!("mission #{mission}"))
            .collect::<Vec<_>>()
            .join(", ");
        for scenario in names(&record["validator_defects"]) {
            if self.defects.iter().any(|defect| {
                defect.owner
                    && defect.source.as_deref() == Some(source.as_str())
                    && defect.scenario == scenario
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
            out.push(Event::Fire {
                key,
                kind: "validator_defect",
                subject: format!("{source} ({named})"),
                evidence: json!({
                    "source": source, "scenario": scenario, "owner": true,
                    "missions": missions, "request": request, "event_id": event_id,
                    "to": record["to"],
                }),
                text: format!(
                    "{named}: the owner's landing (request #{}) on {source} was accepted \
                     without {scenario}, which failed on main too: until it passes again, \
                     nothing checks what it checks. It clears once a gate passes it, it \
                     leaves the gate directory, or these missions are closed",
                    request.unwrap_or_default()
                ),
                notice: false,
            });
        }
    }

    /// `validator_defect` from a task's gate that ended on one (`host_fault`,
    /// evidence `validator_defect`): one per mission and scenario. A gating
    /// of a mission an open alert names clears it when it names the
    /// scenario `quarantined`, lists it in `passed` or `reused`, or carries
    /// `scenario_names` without it (gone: the missions on one source share
    /// a gate directory); a task's alert also at the mission's next
    /// `accepted` or `rejected` gating (its gates judge again).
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
            let base = json!({"event_id": event_id, "record": "task.gated", "task": task});
            let with = |cause: &str, extra: Value| {
                let mut evidence = base.clone();
                if let (Value::Object(map), Value::Object(more)) = (&mut evidence, extra) {
                    map.insert("cause".to_string(), json!(cause));
                    map.extend(more);
                }
                evidence
            };
            if quarantined.contains(&defect.scenario) {
                Some(with("quarantined", json!({"quarantined": defect.scenario})))
            } else if passed.contains(&defect.scenario) {
                Some(with("passed", json!({"scenario": defect.scenario})))
            } else if present
                .as_ref()
                .is_some_and(|present| !present.contains(&defect.scenario))
            {
                Some(with("gone", json!({"scenario": defect.scenario})))
            } else if judged && !defect.owner {
                Some(with("judged", json!({"verdict": record["verdict"]})))
            } else {
                None
            }
        });
        if record["verdict"].as_str() != Some("host_fault")
            || record["evidence"].as_str() != Some("validator_defect")
        {
            return;
        }
        for scenario in names(&record["validator_defects"]) {
            if self.defects.iter().any(|defect| {
                !defect.owner && defect.scenario == scenario && defect.missions == [mission]
            }) {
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
            out.push(Event::Fire {
                key,
                kind: "validator_defect",
                subject: format!("mission #{mission}"),
                evidence: json!({
                    "mission": mission, "missions": [mission], "scenario": scenario,
                    "owner": false, "task": task, "event_id": event_id,
                }),
                text: format!(
                    "mission #{mission}: {scenario} fails on the base too (task #{task}'s gate): \
                     no task's candidate that fails it gets a verdict until it is fixed or \
                     quarantined"
                ),
                notice: false,
            });
        }
    }

    /// Clear each open `validator_defect` whose missions are all closed:
    /// at a `mission.closed` (`closing`, its event) of one of them, or at
    /// start (`None`) for those read back, naming the last closing then
    /// (or, when that is not later than the alert, the start's reading).
    pub(super) fn closed_defects(
        &mut self,
        closing: Option<(i64, i64)>,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        let missions = &self.missions;
        let all_closed = |defect: &Defect| {
            !defect.missions.is_empty()
                && defect
                    .missions
                    .iter()
                    .all(|mission| missions.get(mission).is_some_and(Mission::closed))
        };
        let last_closing = |defect: &Defect| {
            defect
                .missions
                .iter()
                .filter_map(|mission| missions.get(mission).and_then(|row| row.closed_event))
                .max()
        };
        let known = &self.known;
        let mut clears = Vec::new();
        let mut kept = Vec::new();
        for defect in std::mem::take(&mut self.defects) {
            let evidence = match closing {
                Some((mission, event_id)) => {
                    (defect.missions.contains(&mission) && all_closed(&defect)).then(|| {
                        json!({"cause": "closed", "event_id": event_id,
                                "record": "mission.closed"})
                    })
                }
                None if all_closed(&defect) => {
                    let fired = known
                        .get(&defect.key)
                        .and_then(|row| row.evidence["event_id"].as_i64());
                    Some(match (last_closing(&defect), fired) {
                        (Some(last), Some(fired)) if last > fired => {
                            json!({"cause": "closed", "event_id": last, "record": "mission.closed"})
                        }
                        (last, _) => json!({"cause": "closed", "closed_event_id": last,
                                            "reading_ms": now}),
                    })
                }
                None => None,
            };
            match evidence {
                Some(evidence) => clears.push(Event::Clear {
                    key: defect.key,
                    evidence,
                }),
                None => kept.push(defect),
            }
        }
        self.defects = kept;
        out.extend(clears);
    }

    /// The open missions' gate directories, when a `validator_defect` is
    /// open: one whose scenario none of them holds any more clears `gone`
    /// ([`Monitor::gone_defects`]).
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
            .filter_map(|entry| {
                Some((
                    entry["mission"].as_i64()?,
                    entry["gate"].as_str().map(str::to_string),
                    entry["source"].as_str().map(str::to_string),
                ))
            })
            .collect();
        self.gone_defects(
            &gates,
            |path| Path::new(path).is_dir(),
            |path| Path::new(path).exists(),
            now,
            out,
        );
    }

    /// Clear each open `validator_defect` whose scenario is in none of the
    /// gate directories its source's open missions judge with now (`gates`:
    /// each open mission, its gate directory and first source): the
    /// deployed scenario set no longer has it (`cause` `gone`, at this
    /// reading, naming the directories read), so no gating is needed to
    /// tell. The source is the alert's own (an owner landing's), else its
    /// missions' (a task's, or an owner's from before alerts were per source,
    /// whose mission may have no gate of its own: a review mission). Kept
    /// when no gate directory is found for it, or one of them is not a
    /// directory now (nothing can be told).
    pub(super) fn gone_defects(
        &mut self,
        gates: &[(i64, Option<String>, Option<String>)],
        is_dir: impl Fn(&str) -> bool,
        exists: impl Fn(&str) -> bool,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        let source_of = |mission: i64| {
            gates
                .iter()
                .find(|(id, _, _)| *id == mission)
                .and_then(|(_, _, source)| source.clone())
        };
        self.clear_defects(out, |defect| {
            let sources: BTreeSet<String> = match &defect.source {
                Some(source) => BTreeSet::from([source.clone()]),
                None => defect.missions.iter().filter_map(|m| source_of(*m)).collect(),
            };
            let dirs: BTreeSet<&str> = gates
                .iter()
                .filter(|(_, _, source)| source.as_ref().is_some_and(|s| sources.contains(s)))
                .filter_map(|(_, gate, _)| gate.as_deref())
                .collect();
            if dirs.is_empty() || !dirs.iter().all(|dir| is_dir(dir)) {
                return None;
            }
            let held = dirs.iter().any(|dir| {
                exists(&Path::new(dir).join(&defect.scenario).to_string_lossy())
            });
            (!held).then(|| {
                json!({"cause": "gone", "reading_ms": now, "gates": dirs.iter().collect::<Vec<_>>()})
            })
        });
    }
}
