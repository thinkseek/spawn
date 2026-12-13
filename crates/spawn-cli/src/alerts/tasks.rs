//! The tasks' alerts: `task_state` notices, a worker's part done, and
//! `task_stalled` from a delivered task's silence.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::missions::apply_cancel;
use super::state::{Event, Mission, Monitor, Task};

/// A worker's task states in which its part is done: what it waits on is
/// the gate, a reviewer, the landing or the owner's hold (objective 057). A
/// `reported` task waits for its gate or its review, `accepted` for its
/// landing, `landing` for its push (or behind a hold), `landed` for nothing.
pub(super) const PART_DONE: [&str; 4] = ["reported", "accepted", "landing", "landed"];

/// The task states in which a worker holds a task: delivered or later, its
/// work (or done), never the supervisor's to assign.
pub(super) const HELD: [&str; 6] = [
    "delivered",
    "revise",
    "reported",
    "accepted",
    "landing",
    "landed",
];

/// Whether `agent` is an ephemeral worker (`agent_worker_*`), which lives
/// for its task: once its part is done it has nothing else to do. A
/// resident outlives its tasks and takes other work (the owner's, the
/// supervisor's), so a task of its past its part says nothing of what it
/// may be stuck on.
pub(super) fn ephemeral(agent: &str) -> bool {
    agent.starts_with("agent_worker_")
}

/// The one command that acts on a worker stuck in its task.
pub(super) fn restart_command(task: i64) -> String {
    format!("spawn task restart --id {task}")
}

/// One factory-stall watch ([`Monitor::task_stall_bounds`]): the alert kind,
/// the task state it watches, the state-entry timestamp field, its threshold
/// in milliseconds (0 disables), the wording naming the established fact
/// that is missing, and whether the watch only applies to a mission
/// configured with a gate directory.
struct StallWatch {
    kind: &'static str,
    state: &'static str,
    since: fn(&Task) -> Option<i64>,
    threshold: i64,
    stalled_what: &'static str,
    /// The gate-wait watch is meaningless for a review-accept mission whose
    /// `gate` is NULL: such a `reported` task waits for a human review, not
    /// for a gate verdict. The revise watch applies to every mission.
    requires_gate: bool,
}

/// The task state a record leaves, or `None` when it leaves it as it was.
fn task_state_after(record: &Value, accept_gate: bool, revisions: i64) -> Option<String> {
    if record["revision"]
        .as_i64()
        .is_some_and(|revision| revision != revisions)
    {
        return None;
    }
    let state = match record["type"].as_str()? {
        "task.assigned" => "assigned",
        "task.delivered" => "delivered",
        "task.reported" => "reported",
        "task.gated" => match record["verdict"].as_str()? {
            "accepted" => "landing",
            "rejected" | "conflict" | "incompatible" => "revise",
            "stale" => {
                if accept_gate {
                    "reported"
                } else {
                    "accepted"
                }
            }
            _ => return None,
        },
        "task.reviewed" => {
            if record["accepted"].as_bool()? {
                "accepted"
            } else {
                "revise"
            }
        }
        "task.landed" => "landed",
        "task.aborted" | "task.over_budget" | "task.cancelled" => "cancelled",
        "task.restarted" => spawn_core::control::remote_restart_reset_state(
            record["redispatch"].as_bool() == Some(true),
            record["revisions"].as_i64().unwrap_or(revisions),
        )?
        .as_str(),
        _ => return None,
    };
    Some(state.to_string())
}

/// Whether the record moves the task's revision count (a rejection, a
/// conflict, an incompatible head or a send-back).
fn bumps_revision(record: &Value) -> bool {
    match record["type"].as_str().unwrap_or_default() {
        "task.gated" => matches!(
            record["verdict"].as_str(),
            Some("rejected" | "conflict" | "incompatible")
        ),
        "task.reviewed" => record["accepted"].as_bool() == Some(false),
        _ => false,
    }
}

/// Task id of a `task.*` control record (`task.restarted` uses `task`).
fn task_record_id(kind: &str, record: &Value) -> Option<i64> {
    record["id"].as_i64().or_else(|| {
        (kind == "task.restarted")
            .then(|| record["task"].as_i64())
            .flatten()
    })
}

impl Monitor {
    /// A task record: its state notice, its mission's counters when it was
    /// gated, 033's notice, and the delivery bound's clearing.
    pub(super) fn task_record(
        &mut self,
        event_id: i64,
        at_ms: i64,
        record: &Value,
        out: &mut Vec<Event>,
    ) {
        let kind = record["type"].as_str().unwrap_or_default();
        let Some(id) = task_record_id(kind, record) else {
            return;
        };
        self.parked_record(event_id, id, record, out);
        if kind == "task.assigned" {
            self.tasks.entry(id).or_insert_with(|| Task {
                mission: record["mission_id"].as_i64().unwrap_or_default(),
                state: None,
                agent: record["agent_id"].as_str().unwrap_or("").to_string(),
                objective: record["objective"].as_i64(),
                revisions: 0,
                assigned_event: Some(event_id),
                assigned_at: at_ms,
                agent_free: true,
                revise_since_ms: None,
                reported_since_ms: None,
            });
        }
        let Some(task) = self.tasks.get(&id).cloned() else {
            return;
        };
        let accept_gate = self
            .missions
            .get(&task.mission)
            .is_some_and(|mission| mission.accept.as_deref() == Some("gate"));
        let guarded = record["revision"]
            .as_i64()
            .is_none_or(|revision| revision == task.revisions);
        if kind == "task.gated" && guarded {
            self.gating(event_id, id, task.mission, record, out);
        }
        if kind == "task.cancelled" {
            // Whoever cancels it (a yield, the owner, an objective solved on
            // the base), as the fold: a cancel of the run's objective ends it.
            self.mission_change(event_id, task.mission, kind, out, |mission| {
                apply_cancel(mission, task.objective);
            });
        }
        let after = task_state_after(record, accept_gate, task.revisions);
        if let Some(after) = after {
            if bumps_revision(record)
                && let Some(entry) = self.tasks.get_mut(&id)
            {
                entry.revisions += 1;
            }
            if task.state.as_deref() != Some(after.as_str()) {
                if let Some(entry) = self.tasks.get_mut(&id) {
                    entry.state = Some(after.clone());
                    Self::note_stall_entry(entry, after.as_str(), at_ms);
                }
                out.push(Event::Fire {
                    key: format!("task_state:{id}:{event_id}"),
                    kind: "task_state",
                    subject: format!("task #{id}"),
                    evidence: json!({
                        "task": id, "mission": task.mission, "objective": task.objective,
                        "agent_id": task.agent.clone(), "from": task.state.clone(),
                        "to": after, "record": kind, "event_id": event_id,
                    }),
                    text: format!(
                        "task #{id}: {} -> {after} (by {kind})",
                        task.state.as_deref().unwrap_or("none")
                    ),
                    notice: true,
                });
                if PART_DONE.contains(&after.as_str()) && ephemeral(&task.agent) {
                    self.part_done(event_id, id, &task.agent, kind, &after, out);
                }
            }
        }
        self.track_idle(event_id, at_ms, kind, task.mission, out);
        if self
            .tasks
            .get(&id)
            .is_some_and(|task| task.state.as_deref() != Some("delivered"))
        {
            for key in self.open_keys("task_stalled", &format!("task #{id}")) {
                out.push(Event::Clear {
                    key,
                    evidence: json!({
                        "task": id,
                        "record": kind,
                        "reading_ms": at_ms,
                    }),
                });
            }
        }
        if self
            .tasks
            .get(&id)
            .is_some_and(|task| task.state.as_deref() != Some("assigned"))
            && let Some(assigned) = task.assigned_event
            && self.is_open(&format!("task_undelivered:{id}:{assigned}"))
        {
            out.push(Event::Clear {
                key: format!("task_undelivered:{id}:{assigned}"),
                evidence: json!({"event_id": event_id, "record": kind}),
            });
        }
    }

    pub(super) fn read_task_activity(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        if self.settings.task_stalled_ms <= 0 {
            self.task_activity(&json!({}), now, out);
            return;
        }
        match store.task_activity() {
            Ok(activity) => self.task_activity(&activity, now, out),
            Err(spawn_core::port::StoreError::Rejected(_)) => {}
            Err(error) => lines.push(format!("alerts: task_activity: {error}")),
        }
    }

    /// Escalate delivered tasks whose silence past real engine output (or
    /// delivery, when no output arrived yet) meets `task_stalled_ms` (#63),
    /// while clearing promptly on new engine output, task completion, or pause.
    pub(super) fn task_activity(&mut self, activity: &Value, now: i64, out: &mut Vec<Event>) {
        let threshold = self.settings.task_stalled_ms;
        let map = activity.as_object();
        self.clear_stale_task_stalls(map, threshold, now, out);
        let mut next_due: Option<i64> = None;
        for (id_str, entry) in map.into_iter().flatten() {
            if let Some(due) = self.evaluate_task_activity_entry(id_str, entry, threshold, now, out)
            {
                next_due = Some(next_due.map_or(due, |known| known.min(due)));
            }
        }
        self.delivered_silence_due_ms = next_due;
    }

    fn clear_stale_task_stalls(
        &self,
        map: Option<&serde_json::Map<String, Value>>,
        threshold: i64,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        let stale_keys: Vec<String> = self
            .known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "task_stalled")
            .filter(|(_, row)| {
                let id_str = row.subject.strip_prefix("task #").unwrap_or_default();
                let missing = map.is_none_or(|entries| !entries.contains_key(id_str));
                let disabled_or_paused = threshold <= 0
                    || id_str
                        .parse::<i64>()
                        .ok()
                        .and_then(|id| self.tasks.get(&id))
                        .and_then(|task| self.missions.get(&task.mission))
                        .is_some_and(|mission| mission.is_paused() || mission.closed());
                missing || disabled_or_paused
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale_keys {
            out.push(Event::Clear {
                key,
                evidence: json!({"reading_ms": now, "reason": "task no longer delivered"}),
            });
        }
    }

    fn evaluate_task_activity_entry(
        &self,
        id_str: &str,
        entry: &Value,
        threshold: i64,
        now: i64,
        out: &mut Vec<Event>,
    ) -> Option<i64> {
        let id: i64 = id_str.parse().ok()?;
        let task = self.tasks.get(&id);
        if task
            .and_then(|t| self.missions.get(&t.mission))
            .is_some_and(|mission| mission.is_paused() || mission.closed())
        {
            return None;
        }
        let since_ms = entry["since_ms"].as_i64()?;
        let at_ms = entry["at_ms"].as_i64();
        let last_event_at_ms = at_ms.unwrap_or(since_ms);
        let silence_ms = now.saturating_sub(last_event_at_ms).max(0);
        let tool_calls = entry["tool_calls"].as_i64().unwrap_or(0);
        let event_name = entry["event"].as_str();
        let subject = format!("task #{id}");
        let open = self.open_keys("task_stalled", &subject);
        let key = format!("task_stalled:{id}:{last_event_at_ms}");
        if threshold <= 0 || silence_ms < threshold {
            for open_key in open {
                out.push(Event::Clear {
                    key: open_key,
                    evidence: json!({
                        "task": id,
                        "since_ms": since_ms,
                        "last_event_at_ms": last_event_at_ms,
                        "silence_ms": silence_ms,
                        "last_event": event_name,
                        "tool_calls": tool_calls,
                        "reading_ms": now,
                    }),
                });
            }
            return (threshold > 0).then(|| last_event_at_ms.saturating_add(threshold));
        }
        for old_key in open.iter().filter(|existing| *existing != &key) {
            out.push(Event::Clear {
                key: old_key.clone(),
                evidence: json!({"task": id, "last_event_at_ms": last_event_at_ms, "reading_ms": now}),
            });
        }
        if !self.known.contains_key(&key) {
            let mut evidence = json!({
                "task": id,
                "since_ms": since_ms,
                "last_event_at_ms": last_event_at_ms,
                "silence_ms": silence_ms,
                "threshold_ms": threshold,
                "last_event": event_name,
                "tool_calls": tool_calls,
                "command": restart_command(id),
                "reading_ms": now,
            });
            if let Some(t) = task {
                evidence["mission"] = json!(t.mission);
                evidence["agent_id"] = json!(t.agent);
            }
            let text = if at_ms.is_some() {
                format!(
                    "task #{id} has been silent in delivered state for {} s (threshold {} s; \
                     last output {} with {} tool calls); `{}` gives it a fresh execution",
                    silence_ms / 1000,
                    threshold / 1000,
                    event_name.unwrap_or("event"),
                    tool_calls,
                    restart_command(id)
                )
            } else {
                format!(
                    "task #{id} has produced no engine output for {} s since delivery \
                     (threshold {} s); `{}` gives it a fresh execution",
                    silence_ms / 1000,
                    threshold / 1000,
                    restart_command(id)
                )
            };
            out.push(Event::Fire {
                key,
                kind: "task_stalled",
                subject,
                evidence,
                text,
                notice: false,
            });
        }
        None
    }

    /// Time the two stall watches from the record that entered the state.
    /// A host-fault verdict maps to no state change (`task_state_after`
    /// returns `None` for it), so a task looping on host faults keeps its
    /// original `reported` episode instead of being re-timed.
    fn note_stall_entry(task: &mut Task, state: &str, at_ms: i64) {
        match state {
            "revise" => {
                task.revise_since_ms = Some(at_ms);
                task.reported_since_ms = None;
            }
            "reported" => {
                task.reported_since_ms = Some(at_ms);
                task.revise_since_ms = None;
            }
            _ => {
                task.revise_since_ms = None;
                task.reported_since_ms = None;
            }
        }
    }

    /// Watchdog-1204 item 2: the two silent factory stalls the measurement
    /// named. A task in `revise` with no new `task.delivered` (the worker's
    /// rework) past `SPAWN_ALERT_TASK_REVISE_STALL_SECS` (default 3600), and
    /// a task in `reported` of a gate-configured mission with no gate verdict
    /// moving it out past `SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS` (default
    /// 7800 = 130 min, above the 120-min gate wall clock). The fold's state
    /// and the state-entry time are the whole signal: a gate start itself
    /// writes no control record, and the task leaves `reported` on its
    /// verdict. A paused or closed mission suppresses both watches; the
    /// gate-wait watch additionally requires `mission.gate` non-null. Each
    /// episode is keyed by its entry timestamp, so a re-entry starts a new
    /// episode and the old open one clears; `plan` wakes the step at the
    /// bound even when no record moves.
    pub(super) fn task_stall_bounds(&self, now: i64, out: &mut Vec<Event>) {
        let watches = [
            StallWatch {
                kind: "task_revise_stalled",
                state: "revise",
                since: |task: &Task| task.revise_since_ms,
                threshold: self.settings.revise_stall_ms,
                stalled_what: "the worker has not delivered its rework",
                requires_gate: false,
            },
            StallWatch {
                kind: "task_gate_wait_stalled",
                state: "reported",
                since: |task: &Task| task.reported_since_ms,
                threshold: self.settings.reported_stall_ms,
                stalled_what: "no gate verdict has moved the task out of reported",
                requires_gate: true,
            },
        ];
        for (id, task) in &self.tasks {
            let mission = self.missions.get(&task.mission);
            for watch in &watches {
                self.evaluate_task_stall(*id, task, mission, now, watch, out);
            }
        }
    }

    /// Clear every open episode of one task's stall watch: the task left
    /// the watched state (or its mission paused, closed or has no gate), so
    /// nothing about it is a stall.
    fn clear_stall_episodes(
        &self,
        id: i64,
        kind: &str,
        state: Option<&str>,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        let subject = format!("task #{id}");
        for key in self.open_keys(kind, &subject) {
            out.push(Event::Clear {
                key,
                evidence: json!({
                    "task": id,
                    "kind": kind,
                    "state": state,
                    "reading_ms": now,
                    "reason": "the task is no longer in the watched state",
                }),
            });
        }
    }

    fn evaluate_task_stall(
        &self,
        id: i64,
        task: &Task,
        mission: Option<&Mission>,
        now: i64,
        watch: &StallWatch,
        out: &mut Vec<Event>,
    ) {
        let kind = watch.kind;
        let state = watch.state;
        let threshold = watch.threshold;
        // Every suppression guard is decided before the subject/key work:
        // a zero threshold disables the watch; the task must still be in
        // the watched state; a paused, halted or closed mission intentionally
        // stops the factory; and the gate-wait watch needs a mission that
        // actually has a gate (a review-accept mission's `reported` waits on
        // a human review). A missing mission row (synthetic pure folds)
        // leaves the watch active, matching the store-backed fold where the
        // row exists.
        let mission_held = mission.is_some_and(|mission| {
            mission.is_paused() || mission.halted.is_some() || mission.closed()
        });
        let gate_missing =
            watch.requires_gate && mission.is_some_and(|mission| !mission.has_gate());
        let inactive =
            threshold <= 0 || task.state.as_deref() != Some(state) || mission_held || gate_missing;
        if inactive {
            self.clear_stall_episodes(id, kind, task.state.as_deref(), now, out);
            return;
        }
        // The entry time is reconstructed at start from the control stream
        // and maintained by the state-transition fold. If it is still
        // unknown (no mapped entry record), do not clear an alert the store
        // already holds open and do not fire: the next transition establishes
        // the episode and its key.
        let Some(since) = (watch.since)(task) else {
            return;
        };
        let subject = format!("task #{id}");
        let open = self.open_keys(kind, &subject);
        let gate = watch
            .requires_gate
            .then(|| self.gate_episode(id, since))
            .flatten();
        let key = gate.as_ref().map_or_else(
            || format!("{kind}:{id}:{since}"),
            |(job, _)| format!("{kind}:{id}:{since}:{job}"),
        );
        let due = since.saturating_add(threshold);
        // An earlier visit to the state (a new entry timestamp), or a gate
        // run the alert belongs to (#742), leaves its episode behind: clear
        // it before considering the current one.
        for old_key in open.iter().filter(|existing| *existing != &key) {
            out.push(Event::Clear {
                key: old_key.clone(),
                evidence: json!({
                    "task": id,
                    "kind": kind,
                    "since_ms": since,
                    "gate_job": gate.as_ref().map(|(job, _)| job),
                    "reading_ms": now,
                    "reason": if gate.is_some() {
                        "a gate run of the same episode started"
                    } else {
                        "a new episode in the same state started"
                    },
                }),
            });
        }
        // A remote gate judging the task, its lease unexpired and inside the
        // grant's own timeout, is the wait's explanation: not a stall. The
        // next reading sees it end, and the bound applies then.
        if watch.requires_gate && self.running_gate(id, now).is_some() {
            return;
        }
        if now < due || self.known.contains_key(&key) {
            return;
        }
        let waited_ms = now.saturating_sub(since);
        let command = restart_command(id);
        let mut evidence = json!({
            "task": id,
            "mission": task.mission,
            "agent_id": task.agent,
            "state": state,
            "since_ms": since,
            "waited_ms": waited_ms,
            "threshold_ms": threshold,
            "command": command,
            "reading_ms": now,
        });
        // The gate run this episode's key names: the run that ended with no
        // verdict, so a restart composes the same key from the row.
        if let Some((job, _)) = &gate {
            evidence["gate_job"] = json!(job);
        }
        let action_hint = if watch.requires_gate {
            match &gate {
                Some((job, _)) => format!(
                    "the last gate run `{job}` ended with no verdict and no gate is running now; \
                     {command} gives it a fresh execution"
                ),
                None => format!(
                    "check integrator and live gate state first; only if no gate is actively running, \
                     `{command}` gives it a fresh execution"
                ),
            }
        } else {
            format!("`{command}` gives it a fresh execution")
        };
        out.push(Event::Fire {
            key,
            kind,
            subject,
            evidence,
            // Only established fold facts: the state, the measured wait,
            // the threshold and what the fold observed missing. No claim
            // about the cause (e.g. a judging-slot loop) is made here; the
            // integrator's own bounded-repeat records carry that diagnosis.
            text: format!(
                "task #{id} has been in `{state}` for {} s (threshold {} s): {}; {action_hint}",
                waited_ms / 1000,
                threshold / 1000,
                watch.stalled_what,
            ),
            notice: false,
        });
    }

    /// A worker's task moved past its part ([`PART_DONE`]) by the record
    /// `event_id`: the worker's open `agent_stuck` (on this task, or one
    /// that names none) clears at it, naming it (objective 057).
    fn part_done(
        &mut self,
        event_id: i64,
        task: i64,
        agent: &str,
        record: &str,
        state: &str,
        out: &mut Vec<Event>,
    ) {
        let open: Vec<String> = self
            .known
            .iter()
            .filter(|(_, row)| {
                row.open()
                    && row.kind == "agent_stuck"
                    && row.evidence["agent_id"].as_str() == Some(agent)
                    && row.evidence["task"]
                        .as_i64()
                        .is_none_or(|named| named == task)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in open {
            out.push(Event::Clear {
                key,
                evidence: json!({
                    "event_id": event_id, "record": record, "task": task, "task_state": state,
                }),
            });
        }
    }
}
