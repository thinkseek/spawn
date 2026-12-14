//! The missions' alerts: `mission_state` notices, `mission_halted`, the
//! owner's pause, `gate_base_disagrees`, `scenario_red` and `mission_idle`,
//! with the fold of a mission's counters they compare.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::state::{Event, Mission, Monitor};
use super::time::idle_words;

/// The five fields a mission's notices compare.
fn snapshot(mission: &Mission) -> Value {
    json!({
        "state": mission.state,
        "halted": mission.halted,
        "gate_rejections": mission.rejections,
        "gate_aborts": mission.aborts,
        "gate_room_escalated": mission.escalated,
    })
}

/// What changed between two snapshots, in one phrase for a person.
fn changed(before: &Value, after: &Value) -> String {
    let mut parts = Vec::new();
    for field in [
        "state",
        "halted",
        "gate_rejections",
        "gate_aborts",
        "gate_room_escalated",
    ] {
        if before[field] != after[field] {
            parts.push(format!(
                "{field} {} -> {}",
                text_of(&before[field]),
                text_of(&after[field])
            ));
        }
    }
    parts.join(", ")
}

fn text_of(value: &Value) -> String {
    match value {
        Value::Null => "none".to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The mission's fold of one record, as far as the five watched fields go.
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
            // `gate` is a JSON string for a configured gate directory and
            // JSON null when the mission is review-only (or the gate was
            // taken away); an empty string counts as no gate.
            mission.gate = if record["gate"].as_str().is_some_and(|gate| !gate.is_empty()) {
                super::state::MissionGate::Gated
            } else {
                super::state::MissionGate::ReviewOnly
            };
            mission.work_source = if record["objectives"].is_object() {
                super::state::MissionWorkSource::Backlog
            } else {
                super::state::MissionWorkSource::Owner
            };
        }
        "task.assigned" if mission.state == "open" => {
            mission.state = "active".to_string();
        }
        "task.aborted" => mission.aborts += 1,
        _ => {}
    }
}

/// The fold's counter changes of a gating of a task of `objective`.
fn apply_gating(mission: &mut Mission, record: &Value, objective: Option<i64>) {
    match record["verdict"].as_str().unwrap_or_default() {
        // A recurring metric's non-improvement: no count, as the store folds it.
        "rejected" if record["metric_only"] == json!(true) => {}
        "rejected" => {
            // The run's objective: the first rejection's task's, kept while
            // every later one is a task of the same objective.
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
    match record["verdict"].as_str().unwrap_or_default() {
        "aborted" => mission.aborts += 1,
        "stale" | "no_room" | "host_fault" => {}
        _ => mission.aborts = 0,
    }
    match record["verdict"].as_str().unwrap_or_default() {
        "no_room" => {
            mission.escalated |= record["escalate"].as_bool().unwrap_or(false);
        }
        "stale" => {}
        _ => mission.escalated = false,
    }
}

/// The fold's change of a cancel of a task of `objective`: one of the
/// objective every rejection of the mission's run was ends that run.
pub(super) fn apply_cancel(mission: &mut Mission, objective: Option<i64>) {
    if objective.is_some() && mission.run_objective == objective {
        mission.rejections = 0;
        mission.run_objective = None;
    }
}

/// 033's record: a host fault that says the base disagrees with itself, with
/// `alert` true.
fn base_disagrees(record: &Value) -> Option<()> {
    (record["type"] == "task.gated"
        && record["verdict"] == "host_fault"
        && record["evidence"] == "base_disagrees"
        && record["alert"].as_bool() == Some(true))
    .then_some(())
}

impl Monitor {
    /// The notices and the halt of one mission's record.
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
            self.missions.entry(id).or_insert_with(|| Mission {
                state: "open".to_string(),
                halted: None,
                rejections: 0,
                run_objective: None,
                aborts: 0,
                escalated: false,
                accept: None,
                // `mission_add` leaves `gate` NULL; the table's accept
                // default is `review`, and a `mission.configured` record is
                // what establishes a gate.
                gate: super::state::MissionGate::ReviewOnly,
                closed_event: None,
                work_source: super::state::MissionWorkSource::Owner,
                idle: None,
                pause: super::state::MissionPause::Running,
            });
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
        if before != after {
            out.push(Event::Fire {
                key: format!("mission_state:{id}:{event_id}"),
                kind: "mission_state",
                subject: format!("mission #{id}"),
                evidence: json!({
                    "mission": id, "record": kind, "event_id": event_id,
                    "before": before, "after": after,
                }),
                text: format!("mission #{id}: {} (by {kind})", changed(&before, &after)),
                notice: true,
            });
        }
        match kind {
            "mission.halted" => {
                let reason = record["reason"].as_str().unwrap_or("halted");
                out.push(Event::Fire {
                    key: format!("mission_halted:{id}:{event_id}"),
                    kind: "mission_halted",
                    subject: format!("mission #{id}"),
                    evidence: json!({
                        "reason": reason, "gate_rejections": counters.0,
                        "gate_aborts": counters.1, "event_id": event_id,
                    }),
                    text: format!("mission #{id} halted: {reason}"),
                    notice: false,
                });
            }
            "mission.closed" => {
                self.closed_defects(Some((id, event_id)), 0, out);
                self.clear_idle(id, event_id, "mission.closed", out);
                for key in self.open_keys("mission_halted", &format!("mission #{id}")) {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({"event_id": event_id, "record": "mission.closed"}),
                    });
                }
            }
            "mission.resumed" => {
                for key in self.open_keys("mission_halted", &format!("mission #{id}")) {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({"event_id": event_id, "record": "mission.resumed"}),
                    });
                }
                self.reset_task_stall_clocks(id, at_ms);
            }
            _ => {}
        }
    }

    /// A `source.moved` with `"clear": [ids...]` clears each named mission's
    /// `main_moved` halt and any open `mission_halted` alert for it.
    pub(super) fn source_moved_clears(
        &mut self,
        event_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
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
            for key in self.open_keys("mission_halted", &format!("mission #{id}")) {
                out.push(Event::Clear {
                    key,
                    evidence: json!({"event_id": event_id, "record": "source.moved"}),
                });
            }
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

    /// Mission ids that already hold an open `mission_halted` row in
    /// `spawn_alerts` before startup history replay runs.
    pub(super) fn pre_existing_halted_missions(&self) -> BTreeSet<i64> {
        self.known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "mission_halted")
            .filter_map(|(key, row)| Self::halted_mission_id(key, &row.subject))
            .collect()
    }

    /// Restore authoritative un-halted / closed mirror state for missions that
    /// already had an open `mission_halted` row before startup replay, so an
    /// in-window `mission.halted` replayed before an un-tracked/SQL un-halt
    /// never masks the mirror truth.
    pub(super) fn sync_mirror_unhalted(&mut self, mirror: &Value, pre_existing: &BTreeSet<i64>) {
        if pre_existing.is_empty() {
            return;
        }
        for entry in mirror["missions"].as_array().into_iter().flatten() {
            let Some(id) = entry["id"].as_i64() else {
                continue;
            };
            if !pre_existing.contains(&id) {
                continue;
            }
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

    /// Startup reconciliation for open `mission_halted` alerts: clear any
    /// still-open `mission_halted` alert whose mirrored mission is no longer
    /// halted (`halted.is_none()`), is closed (`closed()` / `closed_event`), or
    /// is absent from `self.missions` (so an older `source.moved` or close
    /// outside the history replay window never leaves a zombie alert open).
    pub(super) fn reconcile_mission_halted(&self, now: i64, out: &mut Vec<Event>) {
        for (key, row) in &self.known {
            if !row.open() || row.kind != "mission_halted" {
                continue;
            }
            let Some(mission_id) = Self::halted_mission_id(key, &row.subject) else {
                continue;
            };
            match self.missions.get(&mission_id) {
                None => out.push(Event::Clear {
                    key: key.clone(),
                    evidence: json!({"reason": "mission absent", "reading_ms": now}),
                }),
                Some(mission) if mission.closed() || mission.closed_event.is_some() => {
                    let fired = row.evidence["event_id"].as_i64();
                    let evidence = match (mission.closed_event, fired) {
                        (Some(closed_event), Some(fired)) if closed_event > fired => json!({
                            "reason": "mission closed",
                            "event_id": closed_event,
                            "record": "mission.closed",
                            "reading_ms": now,
                        }),
                        (closed_event, _) => json!({
                            "reason": "mission closed",
                            "closed_event_id": closed_event,
                            "reading_ms": now,
                        }),
                    };
                    out.push(Event::Clear {
                        key: key.clone(),
                        evidence,
                    });
                }
                Some(mission) if mission.halted.is_none() => out.push(Event::Clear {
                    key: key.clone(),
                    evidence: json!({"reason": "mission no longer halted", "reading_ms": now}),
                }),
                Some(_) => {}
            }
        }
    }

    /// The owner's pause or its resume (objective 099). A pause clears the
    /// mission's open `mission_idle` alert, naming its record, and none
    /// fires while it lasts; the resume (`mission.unpaused`) starts a
    /// mission with no task in work idle again from its own record, and
    /// restarts its waiting tasks' stall watches ([`Self::reset_task_stall_clocks`]).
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
            mission.pause = super::state::MissionPause::Paused;
            self.clear_idle(id, event_id, "mission.paused", out);
            return;
        }
        let was_paused = mission.is_paused();
        mission.pause = super::state::MissionPause::Running;
        if mission.idle.is_some() {
            mission.idle = Some((at_ms, event_id));
        }
        if was_paused {
            self.reset_task_stall_clocks(id, at_ms);
        }
    }

    /// Restart the two factory stall watches of a mission's waiting tasks
    /// at the record that ends its halt or pause (`at_ms`): a task that
    /// waited in `reported` or `revise` across the hold kept its pre-hold
    /// state-entry time, which is not the wait the resume starts. Each gets
    /// a fresh window from the resume's own time; an earlier open episode
    /// then clears as a new one in the same state would.
    ///
    /// The advance is strictly monotonic. A task that entered its state
    /// after `at_ms` did not wait across the hold, so its own (later) entry
    /// time stands. This matters at start: [`Self::seed_task_stall_since`]
    /// already times the tasks the mirror folded with their real current
    /// entry times, and the history replay then feeds every
    /// `mission.halted` / `mission.resumed` and `mission.paused` /
    /// `mission.unpaused` from the past week, hours or days before those
    /// tasks existed. Writing `at_ms` blindly rewound them and fired a false
    /// `task_gate_wait_stalled` / `task_revise_stalled` for an entry time
    /// the task never had. An unknown entry time (`None`) stays unknown: the
    /// resume cannot tell whether an untimed task waited across the hold, and
    /// a guessed `at_ms` is exactly the stale episode this avoids.
    fn reset_task_stall_clocks(&mut self, mission: i64, at_ms: i64) {
        for task in self.tasks.values_mut() {
            if task.mission != mission {
                continue;
            }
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

    /// The open `scenario_red` alerts the store holds, by mission and
    /// scenario: a main still red on a scenario stays one alert, however old
    /// its first record is (the history read back on start is a week).
    pub(super) fn seed_red(&mut self) {
        for (key, row) in &self.known {
            if row.open() && row.kind == "scenario_red" {
                let mission = row.evidence["mission"].as_i64();
                let scenario = row.evidence["scenario"].as_str();
                if let (Some(mission), Some(scenario)) = (mission, scenario) {
                    self.red
                        .insert((mission, scenario.to_string()), key.clone());
                }
            }
        }
    }

    /// `scenario_red`: opened by a gating that names a scenario main is red
    /// on, once per mission and scenario; cleared by a later accepted gating
    /// of the mission that does not name it.
    fn red_scenarios(
        &mut self,
        event_id: i64,
        task: i64,
        mission_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let named: Vec<String> = record["main_red_scenarios"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        // The claim is an observation by this gate on this base, not a
        // present fact about main (issue #71 (B)): the text says whose gate
        // and which base; the alert's fired time says when.
        let base = record["base"]
            .as_str()
            .map(|base| format!(" (base {})", base.get(..8).unwrap_or(base)))
            .unwrap_or_default();
        for scenario in &named {
            let at = (mission_id, scenario.clone());
            if self.red.contains_key(&at) {
                continue;
            }
            let key = format!("scenario_red:{mission_id}:{scenario}:{event_id}");
            self.red.insert(at, key.clone());
            out.push(Event::Fire {
                key,
                kind: "scenario_red",
                subject: format!("mission #{mission_id}"),
                evidence: json!({
                    "mission": mission_id, "scenario": scenario, "task": task,
                    "base": record["base"], "event_id": event_id,
                }),
                text: format!(
                    "mission #{mission_id}: task #{task}'s gate found main red on {scenario}\
{base}: solved on an ancestor of the base, unsolved on it"
                ),
                notice: false,
            });
        }
        if record["verdict"].as_str() != Some("accepted") {
            return;
        }
        let green: Vec<(i64, String)> = self
            .red
            .keys()
            .filter(|(mission, scenario)| *mission == mission_id && !named.contains(scenario))
            .cloned()
            .collect();
        for at in green {
            if let Some(key) = self.red.remove(&at) {
                out.push(Event::Clear {
                    key,
                    evidence: json!({
                        "event_id": event_id, "record": "task.gated", "task": task,
                        "base": record["base"],
                    }),
                });
            }
        }
    }

    /// The `mission_state` notice of a record after which a mission's
    /// watched fields differ (`change` applies the record's fold).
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
        if before != after {
            out.push(Event::Fire {
                key: format!("mission_state:{mission_id}:{event_id}"),
                kind: "mission_state",
                subject: format!("mission #{mission_id}"),
                evidence: json!({
                    "mission": mission_id, "record": kind, "event_id": event_id,
                    "before": before, "after": after,
                }),
                text: format!(
                    "mission #{mission_id}: {} (by {kind})",
                    changed(&before, &after)
                ),
                notice: true,
            });
        }
    }

    /// A gating's mission counters, and 033's base disagreement.
    pub(super) fn gating(
        &mut self,
        event_id: i64,
        task: i64,
        mission_id: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let objective = self.tasks.get(&task).and_then(|task| task.objective);
        self.mission_change(event_id, mission_id, "task.gated", out, |mission| {
            apply_gating(mission, record, objective);
        });
        self.red_scenarios(event_id, task, mission_id, record, out);
        self.task_defects(event_id, task, mission_id, record, out);
        if base_disagrees(record).is_some() {
            out.push(Event::Fire {
                key: format!("gate_base_disagrees:{event_id}"),
                kind: "gate_base_disagrees",
                subject: format!("mission #{mission_id}"),
                evidence: json!({
                    "task": task, "mission": mission_id,
                    "scenario": record["scenario"], "exits": record["exits"],
                    "base_disagrees": record["base_disagrees"],
                    "setup_s": record.get("setup_s").cloned().unwrap_or(Value::Null),
                    "due_ms": record["due_ms"], "event_id": event_id,
                }),
                text: format!(
                    "mission #{mission_id}: the base disagrees with itself (task #{task}, {} \
times in a row)",
                    record["base_disagrees"].as_i64().unwrap_or_default()
                ),
                notice: true,
            });
        }
    }

    /// Whether a task of `mission` is in work: assigned, delivered,
    /// reported, sent back, gated, landing or held (not landed, accepted or
    /// cancelled).
    fn in_work(&self, mission: i64) -> bool {
        self.tasks.values().any(|task| {
            task.mission == mission
                && !matches!(
                    task.state.as_deref(),
                    Some("landed" | "accepted" | "cancelled")
                )
        })
    }

    /// A task record's part in `mission_idle`: an assignment ends the
    /// mission's idle time and clears its alert; a record that ends a task
    /// (or follows an ended one) with no task of the mission in work after
    /// it starts it, at that record.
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
        if !ended || self.in_work(mission) {
            return;
        }
        // The latest such record, as the store's mirror reads it on start
        // (a restart's history is read with the tasks' states as they are).
        if let Some(entry) = self.missions.get_mut(&mission) {
            entry.idle = Some((at_ms, event_id));
        }
    }

    /// Clear the mission's open `mission_idle` alert, naming the record.
    fn clear_idle(&self, mission: i64, event_id: i64, record: &str, out: &mut Vec<Event>) {
        for key in self.open_keys("mission_idle", &format!("mission #{mission}")) {
            out.push(Event::Clear {
                key,
                evidence: json!({"event_id": event_id, "record": record}),
            });
        }
    }

    /// The idle missions' reading (`mission_idle`): a mission not closed
    /// that takes its work from an objective backlog, with no task in work
    /// since its last task ended `SPAWN_ALERT_MISSION_IDLE_SECS` ago or
    /// more, fires once (its key names the record that ended that task).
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
            if mission.closed()
                || !mission.is_backlog()
                || mission.is_paused()
                || now.saturating_sub(since_ms) < bound
                || self.in_work(*id)
                || self.known.contains_key(&key)
                || !self.open_keys("mission_idle", &subject).is_empty()
            {
                continue;
            }
            let idle_ms = now.saturating_sub(since_ms);
            out.push(Event::Fire {
                key,
                kind: "mission_idle",
                subject: subject.clone(),
                evidence: json!({
                    "mission": id, "since_ms": since_ms, "event_id": event_id,
                    "idle_ms": idle_ms, "reading_ms": now,
                }),
                text: format!(
                    "{subject} has had no task in work for {} since its last task ended: \
                     its objective backlog has nothing open to assign",
                    idle_words(idle_ms)
                ),
                notice: false,
            });
        }
    }
}
