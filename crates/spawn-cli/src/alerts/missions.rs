//! Mission alerts: `mission_state`, `mission_halted`, `gate_base_disagrees`, `scenario_red`, and `mission_idle`.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::state::{Event, Mission, MissionGate, MissionPause, MissionWorkSource, Monitor};
use super::util::idle_words;

const MISSION_FIELDS: [&str; 5] = [
    "state",
    "halted",
    "gate_rejections",
    "gate_aborts",
    "gate_room_escalated",
];

fn snapshot(m: &Mission) -> Value {
    json!({
        "state": m.state, "halted": m.halted, "gate_rejections": m.rejections,
        "gate_aborts": m.aborts, "gate_room_escalated": m.escalated,
    })
}

fn text_of(value: &Value) -> String {
    match value {
        Value::Null => "none".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn changed(before: &Value, after: &Value) -> String {
    MISSION_FIELDS
        .iter()
        .filter(|&&f| before[f] != after[f])
        .map(|&f| format!("{f} {} -> {}", text_of(&before[f]), text_of(&after[f])))
        .collect::<Vec<_>>()
        .join(", ")
}

fn emit_mission_state(
    id: i64,
    event_id: i64,
    kind: &str,
    before: &Value,
    after: &Value,
    out: &mut Vec<Event>,
) {
    if before != after {
        let diff = changed(before, after);
        out.push(Event::notice(
            format!("mission_state:{id}:{event_id}"),
            "mission_state",
            format!("mission #{id}"),
            json!({
                "mission": id, "record": kind, "event_id": event_id,
                "before": before, "after": after,
            }),
            format!("mission #{id}: {diff} (by {kind})"),
        ));
    }
}

fn apply_mission(mission: &mut Mission, record: &Value) {
    match record["type"].as_str().unwrap_or_default() {
        "mission.closed" => {
            if let Some(state) = record["state"].as_str() {
                mission.state = state.to_string();
            }
        }
        "mission.halted" => {
            mission.halted = Some(record["reason"].as_str().unwrap_or("halted").to_string());
        }
        "mission.resumed" => {
            mission.halted = None;
            mission.rejections = 0;
            mission.run_objective = None;
            mission.aborts = 0;
            mission.escalated = false;
        }
        "mission.configured" => {
            mission.accept = record["accept"].as_str().map(str::to_string);
            mission.gate = if record["gate"].as_str().is_some_and(|g| !g.is_empty()) {
                MissionGate::Gated
            } else {
                MissionGate::ReviewOnly
            };
            mission.work_source = if record["objectives"].is_object() {
                MissionWorkSource::Backlog
            } else {
                MissionWorkSource::Owner
            };
        }
        "task.assigned" if mission.state == "open" => mission.state = "active".to_string(),
        "task.aborted" => mission.aborts += 1,
        _ => {}
    }
}

fn apply_gating(mission: &mut Mission, record: &Value, objective: Option<i64>) {
    let verdict = record["verdict"].as_str().unwrap_or_default();
    match verdict {
        "rejected" if record["metric_only"] == json!(true) => {}
        "rejected" => {
            mission.run_objective = if mission.rejections == 0 {
                objective
            } else {
                mission.run_objective.filter(|run| Some(*run) == objective)
            };
            mission.rejections += 1;
        }
        "accepted" => {
            mission.rejections = 0;
            mission.run_objective = None;
        }
        _ => {}
    }
    match verdict {
        "aborted" => mission.aborts += 1,
        "stale" | "no_room" | "host_fault" => {}
        _ => mission.aborts = 0,
    }
    match verdict {
        "no_room" => mission.escalated |= record["escalate"].as_bool().unwrap_or(false),
        "stale" => {}
        _ => mission.escalated = false,
    }
}

pub(super) fn apply_cancel(mission: &mut Mission, objective: Option<i64>) {
    if objective.is_some() && mission.run_objective == objective {
        mission.rejections = 0;
        mission.run_objective = None;
    }
}

fn base_disagrees(record: &Value) -> bool {
    record["type"] == "task.gated"
        && record["verdict"] == "host_fault"
        && record["evidence"] == "base_disagrees"
        && record["alert"].as_bool() == Some(true)
}

impl Monitor {
    pub(super) fn mission_record(
        &mut self,
        event_id: i64,
        at_ms: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let kind = record["type"].as_str().unwrap_or_default();
        let Some(id) = record["id"].as_i64() else {
            return;
        };
        if kind == "mission.added" {
            self.missions.entry(id).or_insert_with(Mission::open_new);
        }
        let Some(mission) = self.missions.get_mut(&id) else {
            return;
        };
        let before = snapshot(mission);
        apply_mission(mission, record);
        if kind == "mission.closed" {
            mission.closed_event = Some(event_id);
        }
        let after = snapshot(mission);
        let counters = (mission.rejections, mission.aborts);
        emit_mission_state(id, event_id, kind, &before, &after, out);
        let subject = format!("mission #{id}");
        match kind {
            "mission.halted" => {
                let reason = record["reason"].as_str().unwrap_or("halted");
                out.push(Event::fire(
                    format!("mission_halted:{id}:{event_id}"),
                    "mission_halted",
                    subject,
                    json!({
                        "reason": reason, "gate_rejections": counters.0,
                        "gate_aborts": counters.1, "event_id": event_id,
                    }),
                    format!("mission #{id} halted: {reason}"),
                ));
            }
            "mission.closed" => {
                self.closed_defects(Some((id, event_id)), 0, out);
                self.clear_idle(id, event_id, "mission.closed", out);
                self.clear_open(
                    "mission_halted",
                    &subject,
                    &json!({"event_id": event_id, "record": "mission.closed"}),
                    out,
                );
            }
            "mission.resumed" => {
                self.clear_open(
                    "mission_halted",
                    &subject,
                    &json!({"event_id": event_id, "record": "mission.resumed"}),
                    out,
                );
                self.reset_task_stall_clocks(id, at_ms);
            }
            _ => {}
        }
    }

    pub(super) fn source_moved_clears(
        &mut self,
        event_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let evidence = json!({"event_id": event_id, "record": "source.moved"});
        for raw in record["clear"].as_array().into_iter().flatten() {
            let Some(id) = raw
                .as_i64()
                .or_else(|| raw.as_str().and_then(|s| s.parse().ok()))
            else {
                continue;
            };
            if let Some(m) = self.missions.get_mut(&id) {
                m.halted = None;
            }
            self.clear_open("mission_halted", &format!("mission #{id}"), &evidence, out);
        }
    }

    fn halted_mission_id(key: &str, subject: &str) -> Option<i64> {
        subject
            .strip_prefix("mission #")
            .and_then(|s| s.parse::<i64>().ok())
            .or_else(|| {
                key.strip_prefix("mission_halted:")
                    .and_then(|rest| rest.split(':').next())
                    .and_then(|s| s.parse::<i64>().ok())
            })
    }

    pub(super) fn pre_existing_halted_missions(&self) -> BTreeSet<i64> {
        self.known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "mission_halted")
            .filter_map(|(key, row)| Self::halted_mission_id(key, &row.subject))
            .collect()
    }

    pub(super) fn sync_mirror_unhalted(&mut self, mirror: &Value, pre_existing: &BTreeSet<i64>) {
        if pre_existing.is_empty() {
            return;
        }
        for entry in mirror["missions"].as_array().into_iter().flatten() {
            let Some(id) = entry["id"].as_i64().filter(|id| pre_existing.contains(id)) else {
                continue;
            };
            let Some(mission) = self.missions.get_mut(&id) else {
                continue;
            };
            if entry["halted"].is_null() {
                mission.halted = None;
            }
            if let Some(state) = entry["state"].as_str() {
                mission.state = state.to_string();
            }
            if let Some(closed_event) = entry["closed_event"].as_i64() {
                mission.closed_event = Some(closed_event);
            }
        }
    }

    pub(super) fn reconcile_mission_halted(&self, now: i64, out: &mut Vec<Event>) {
        for (key, row) in &self.known {
            if !row.open() || row.kind != "mission_halted" {
                continue;
            }
            let Some(mission_id) = Self::halted_mission_id(key, &row.subject) else {
                continue;
            };
            let evidence = match self.missions.get(&mission_id) {
                None => Some(json!({"reason": "mission absent", "reading_ms": now})),
                Some(m) if m.closed() || m.closed_event.is_some() => {
                    let fired = row.evidence["event_id"].as_i64();
                    Some(match (m.closed_event, fired) {
                        (Some(closed), Some(fired)) if closed > fired => json!({
                            "reason": "mission closed", "event_id": closed,
                            "record": "mission.closed", "reading_ms": now,
                        }),
                        (closed, _) => json!({
                            "reason": "mission closed", "closed_event_id": closed,
                            "reading_ms": now,
                        }),
                    })
                }
                Some(m) if m.halted.is_none() => {
                    Some(json!({"reason": "mission no longer halted", "reading_ms": now}))
                }
                Some(_) => None,
            };
            if let Some(evidence) = evidence {
                out.push(Event::clear(key.clone(), evidence));
            }
        }
    }

    pub(super) fn pause_record(
        &mut self,
        event_id: i64,
        at_ms: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let Some(id) = record["id"].as_i64() else {
            return;
        };
        let Some(mission) = self.missions.get_mut(&id) else {
            return;
        };
        if record["type"] == "mission.paused" {
            mission.pause = MissionPause::Paused;
            self.clear_idle(id, event_id, "mission.paused", out);
            return;
        }
        let was_paused = mission.is_paused();
        mission.pause = MissionPause::Running;
        if mission.idle.is_some() {
            mission.idle = Some((at_ms, event_id));
        }
        if was_paused {
            self.reset_task_stall_clocks(id, at_ms);
        }
    }

    fn reset_task_stall_clocks(&mut self, mission: i64, at_ms: i64) {
        for task in self.tasks.values_mut().filter(|t| t.mission == mission) {
            match task.state.as_deref() {
                Some("reported") => {
                    task.reported_since_ms = task.reported_since_ms.map(|prev| prev.max(at_ms));
                }
                Some("revise") => {
                    task.revise_since_ms = task.revise_since_ms.map(|prev| prev.max(at_ms));
                }
                _ => {}
            }
        }
    }

    pub(super) fn seed_red(&mut self) {
        for (key, row) in &self.known {
            if row.open()
                && row.kind == "scenario_red"
                && let (Some(mission), Some(scenario)) = (
                    row.evidence["mission"].as_i64(),
                    row.evidence["scenario"].as_str(),
                )
            {
                self.red
                    .insert((mission, scenario.to_string()), key.clone());
            }
        }
    }

    fn red_scenarios(
        &mut self,
        event_id: i64,
        task: i64,
        mission_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let named: Vec<String> = super::defects::names(&record["main_red_scenarios"]);
        let base = record["base"]
            .as_str()
            .map(|b| format!(" (base {})", b.get(..8).unwrap_or(b)))
            .unwrap_or_default();
        for scenario in &named {
            let at = (mission_id, scenario.clone());
            if self.red.contains_key(&at) {
                continue;
            }
            let key = format!("scenario_red:{mission_id}:{scenario}:{event_id}");
            self.red.insert(at, key.clone());
            out.push(Event::fire(
                key,
                "scenario_red",
                format!("mission #{mission_id}"),
                json!({
                    "mission": mission_id, "scenario": scenario, "task": task,
                    "base": record["base"], "event_id": event_id,
                }),
                format!(
                    "mission #{mission_id}: task #{task}'s gate found main red on {scenario}\
{base}: solved on an ancestor of the base, unsolved on it"
                ),
            ));
        }
        if record["verdict"].as_str() != Some("accepted") {
            return;
        }
        let green: Vec<(i64, String)> = self
            .red
            .keys()
            .filter(|(m, s)| *m == mission_id && !named.contains(s))
            .cloned()
            .collect();
        let evidence = json!({
            "event_id": event_id, "record": "task.gated", "task": task, "base": record["base"],
        });
        for at in green {
            if let Some(key) = self.red.remove(&at) {
                out.push(Event::clear(key, evidence.clone()));
            }
        }
    }

    pub(super) fn mission_change(
        &mut self,
        event_id: i64,
        mission_id: i64,
        kind: &str,
        out: &mut Vec<Event>,
        change: impl FnOnce(&mut Mission),
    ) {
        let Some(mission) = self.missions.get_mut(&mission_id) else {
            return;
        };
        let before = snapshot(mission);
        change(mission);
        let after = snapshot(mission);
        emit_mission_state(mission_id, event_id, kind, &before, &after, out);
    }

    pub(super) fn gating(
        &mut self,
        event_id: i64,
        task: i64,
        mission_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let objective = self.tasks.get(&task).and_then(|t| t.objective);
        self.mission_change(event_id, mission_id, "task.gated", out, |m| {
            apply_gating(m, record, objective);
        });
        self.red_scenarios(event_id, task, mission_id, record, out);
        self.task_defects(event_id, task, mission_id, record, out);
        if base_disagrees(record) {
            out.push(Event::notice(
                format!("gate_base_disagrees:{event_id}"),
                "gate_base_disagrees",
                format!("mission #{mission_id}"),
                json!({
                    "task": task, "mission": mission_id,
                    "scenario": record["scenario"], "exits": record["exits"],
                    "base_disagrees": record["base_disagrees"],
                    "setup_s": record.get("setup_s").cloned().unwrap_or(Value::Null),
                    "due_ms": record["due_ms"], "event_id": event_id,
                }),
                format!(
                    "mission #{mission_id}: the base disagrees with itself (task #{task}, {} \
times in a row)",
                    record["base_disagrees"].as_i64().unwrap_or_default()
                ),
            ));
        }
    }

    fn in_work(&self, mission: i64) -> bool {
        self.tasks.values().any(|t| {
            t.mission == mission
                && !matches!(
                    t.state.as_deref(),
                    Some("landed" | "accepted" | "cancelled")
                )
        })
    }

    pub(super) fn track_idle(
        &mut self,
        event_id: i64,
        at_ms: i64,
        kind: &str,
        mission: i64,
        out: &mut Vec<Event>,
    ) {
        if kind == "task.assigned" {
            if let Some(entry) = self.missions.get_mut(&mission) {
                entry.idle = None;
            }
            self.clear_idle(mission, event_id, kind, out);
            return;
        }
        let ended = matches!(
            kind,
            "task.landed"
                | "task.cancelled"
                | "task.aborted"
                | "task.over_budget"
                | "task.reviewed"
                | "task.gated"
        );
        if ended
            && !self.in_work(mission)
            && let Some(entry) = self.missions.get_mut(&mission)
        {
            entry.idle = Some((at_ms, event_id));
        }
    }

    fn clear_idle(&self, mission: i64, event_id: i64, record: &str, out: &mut Vec<Event>) {
        self.clear_open(
            "mission_idle",
            &format!("mission #{mission}"),
            &json!({"event_id": event_id, "record": record}),
            out,
        );
    }

    pub(super) fn read_idle(&self, now: i64, out: &mut Vec<Event>) {
        let bound = self.settings.mission_idle_ms;
        if bound <= 0 {
            return;
        }
        let mut ids: Vec<&i64> = self.missions.keys().collect();
        ids.sort_unstable();
        for id in ids {
            let mission = &self.missions[id];
            let Some((since_ms, event_id)) = mission.idle else {
                continue;
            };
            let subject = format!("mission #{id}");
            let key = format!("mission_idle:{id}:{event_id}");
            let idle_ms = now.saturating_sub(since_ms);
            if mission.closed()
                || !mission.is_backlog()
                || mission.is_paused()
                || idle_ms < bound
                || self.in_work(*id)
                || self.known.contains_key(&key)
                || !self.open_keys("mission_idle", &subject).is_empty()
            {
                continue;
            }
            out.push(Event::fire(
                key,
                "mission_idle",
                subject.clone(),
                json!({
                    "mission": id, "since_ms": since_ms, "event_id": event_id,
                    "idle_ms": idle_ms, "reading_ms": now,
                }),
                format!(
                    "{subject} has had no task in work for {} since its last task ended: \
                     its objective backlog has nothing open to assign",
                    idle_words(idle_ms)
                ),
            ));
        }
    }

    pub(super) fn pr_opened_record(&mut self, event_id: i64, record: &Value, out: &mut Vec<Event>) {
        let Some(id) = record["id"].as_i64() else {
            return;
        };
        let url = record["url"].as_str().unwrap_or_default();
        if self
            .tasks
            .get(&id)
            .is_none_or(|t| matches!(t.state.as_deref(), None | Some("reported" | "landing")))
        {
            self.open_prs.insert(id, url.to_string());
        }
        self.clear_open(
            "task_gate_wait_stalled",
            &format!("task #{id}"),
            &json!({"event_id": event_id, "record": "task.pr_opened", "url": url}),
            out,
        );
    }

    pub(super) fn clear_open_pr_for(&mut self, id: i64, kind: &str) {
        if matches!(
            kind,
            "task.landed"
                | "task.gated"
                | "task.cancelled"
                | "task.aborted"
                | "task.over_budget"
                | "task.reported"
                | "task.restarted"
        ) {
            self.open_prs.remove(&id);
        }
    }

    pub(super) fn has_open_pr(&self, id: i64) -> bool {
        self.open_prs.contains_key(&id)
    }
}
