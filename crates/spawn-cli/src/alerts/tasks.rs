//! Task alerts: `task_state` notices, `task_stalled`, `task_revise_stalled`, and `task_gate_wait_stalled`.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::missions::apply_cancel;
use super::state::{Event, Mission, Monitor, Task};

pub(super) const PART_DONE: [&str; 4] = ["reported", "accepted", "landing", "landed"];
pub(super) const HELD: [&str; 6] = [
    "delivered",
    "revise",
    "reported",
    "accepted",
    "landing",
    "landed",
];

pub(super) fn ephemeral(agent: &str) -> bool {
    agent.starts_with("agent_worker_")
}

pub(super) fn restart_command(task: i64) -> String {
    format!("spawn task restart --id {task}")
}

struct StallWatch {
    kind: &'static str,
    state: &'static str,
    since: fn(&Task) -> Option<i64>,
    threshold: i64,
    stalled_what: &'static str,
    requires_gate: bool,
}

fn task_state_after(record: &Value, accept_gate: bool, revisions: i64) -> Option<String> {
    if record["revision"].as_i64().is_some_and(|r| r != revisions) {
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

fn task_record_id(kind: &str, record: &Value) -> Option<i64> {
    record["id"].as_i64().or_else(|| {
        (kind == "task.restarted")
            .then(|| record["task"].as_i64())
            .flatten()
    })
}

impl Monitor {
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
        self.clear_open_pr_for(id, kind);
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
            .is_some_and(|m| m.accept.as_deref() == Some("gate"));
        if kind == "task.gated"
            && record["revision"]
                .as_i64()
                .is_none_or(|r| r == task.revisions)
        {
            self.gating(event_id, id, task.mission, record, out);
        }
        if kind == "task.cancelled" {
            self.mission_change(event_id, task.mission, kind, out, |m| {
                apply_cancel(m, task.objective);
            });
        }
        if let Some(after) = task_state_after(record, accept_gate, task.revisions) {
            if bumps_revision(record)
                && let Some(entry) = self.tasks.get_mut(&id)
            {
                entry.revisions += 1;
            }
            if task.state.as_deref() != Some(after.as_str()) {
                if let Some(entry) = self.tasks.get_mut(&id) {
                    entry.state = Some(after.clone());
                    Self::note_stall_entry(entry, &after, at_ms);
                }
                out.push(Event::notice(
                    format!("task_state:{id}:{event_id}"),
                    "task_state",
                    format!("task #{id}"),
                    json!({
                        "task": id, "mission": task.mission, "objective": task.objective,
                        "agent_id": task.agent.clone(), "from": task.state.clone(),
                        "to": after, "record": kind, "event_id": event_id,
                    }),
                    format!(
                        "task #{id}: {} -> {after} (by {kind})",
                        task.state.as_deref().unwrap_or("none")
                    ),
                ));
                if PART_DONE.contains(&after.as_str()) && ephemeral(&task.agent) {
                    self.part_done(event_id, id, &task.agent, kind, &after, out);
                }
            }
        }
        self.track_idle(event_id, at_ms, kind, task.mission, out);
        let cur_state = self.tasks.get(&id).and_then(|t| t.state.as_deref());
        if cur_state.is_some() && cur_state != Some("delivered")
            || self.tasks.get(&id).is_some_and(|t| t.state.is_none())
        {
            self.clear_open(
                "task_stalled",
                &format!("task #{id}"),
                &json!({"task": id, "record": kind, "reading_ms": at_ms}),
                out,
            );
        }
        if self
            .tasks
            .get(&id)
            .is_some_and(|t| t.state.as_deref() != Some("assigned"))
            && let Some(assigned) = task.assigned_event
        {
            let key = format!("task_undelivered:{id}:{assigned}");
            if self.is_open(&key) {
                out.push(Event::clear(
                    key,
                    json!({"event_id": event_id, "record": kind}),
                ));
            }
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

    pub(super) fn task_activity(&mut self, activity: &Value, now: i64, out: &mut Vec<Event>) {
        let threshold = self.settings.task_stalled_ms;
        let map = activity.as_object();
        self.clear_stale_task_stalls(map, threshold, now, out);
        self.delivered_silence_due_ms = map
            .into_iter()
            .flatten()
            .filter_map(|(id_str, entry)| {
                self.evaluate_task_activity_entry(id_str, entry, threshold, now, out)
            })
            .min();
    }

    fn clear_stale_task_stalls(
        &self,
        map: Option<&serde_json::Map<String, Value>>,
        threshold: i64,
        now: i64,
        out: &mut Vec<Event>,
    ) {
        let stale: Vec<String> = self
            .known
            .iter()
            .filter(|(_, row)| row.open() && row.kind == "task_stalled")
            .filter(|(_, row)| {
                let id_str = row.subject.strip_prefix("task #").unwrap_or_default();
                map.is_none_or(|entries| !entries.contains_key(id_str))
                    || threshold <= 0
                    || id_str
                        .parse::<i64>()
                        .ok()
                        .and_then(|id| self.tasks.get(&id))
                        .and_then(|t| self.missions.get(&t.mission))
                        .is_some_and(|m| m.is_paused() || m.closed())
            })
            .map(|(k, _)| k.clone())
            .collect();
        Self::clear_keys(
            stale,
            &json!({"reading_ms": now, "reason": "task no longer delivered"}),
            out,
        );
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
            .is_some_and(|m| m.is_paused() || m.closed())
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
            Self::clear_keys(
                open,
                &json!({
                    "task": id, "since_ms": since_ms, "last_event_at_ms": last_event_at_ms,
                    "silence_ms": silence_ms, "last_event": event_name,
                    "tool_calls": tool_calls, "reading_ms": now,
                }),
                out,
            );
            return (threshold > 0).then(|| last_event_at_ms.saturating_add(threshold));
        }
        Self::clear_keys(
            open.into_iter().filter(|existing| existing != &key),
            &json!({"task": id, "last_event_at_ms": last_event_at_ms, "reading_ms": now}),
            out,
        );
        if !self.known.contains_key(&key) {
            let cmd = restart_command(id);
            let mut evidence = json!({
                "task": id, "since_ms": since_ms, "last_event_at_ms": last_event_at_ms,
                "silence_ms": silence_ms, "threshold_ms": threshold, "last_event": event_name,
                "tool_calls": tool_calls, "command": cmd, "reading_ms": now,
            });
            if let Some(t) = task {
                evidence["mission"] = json!(t.mission);
                evidence["agent_id"] = json!(t.agent);
            }
            let text = if at_ms.is_some() {
                format!(
                    "task #{id} has been silent in delivered state for {} s (threshold {} s; \
                     last output {} with {} tool calls); `{cmd}` gives it a fresh execution",
                    silence_ms / 1000,
                    threshold / 1000,
                    event_name.unwrap_or("event"),
                    tool_calls,
                )
            } else {
                format!(
                    "task #{id} has produced no engine output for {} s since delivery \
                     (threshold {} s); `{cmd}` gives it a fresh execution",
                    silence_ms / 1000,
                    threshold / 1000,
                )
            };
            out.push(Event::fire(key, "task_stalled", subject, evidence, text));
        }
        None
    }

    fn note_stall_entry(task: &mut Task, state: &str, at_ms: i64) {
        task.revise_since_ms = (state == "revise").then_some(at_ms);
        task.reported_since_ms = (state == "reported").then_some(at_ms);
    }

    pub(super) fn task_stall_bounds(&self, now: i64, out: &mut Vec<Event>) {
        let watches = [
            StallWatch {
                kind: "task_revise_stalled",
                state: "revise",
                since: |t| t.revise_since_ms,
                threshold: self.settings.revise_stall_ms,
                stalled_what: "the worker has not delivered its rework",
                requires_gate: false,
            },
            StallWatch {
                kind: "task_gate_wait_stalled",
                state: "reported",
                since: |t| t.reported_since_ms,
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

    fn evaluate_task_stall(
        &self,
        id: i64,
        task: &Task,
        mission: Option<&Mission>,
        now: i64,
        watch: &StallWatch,
        out: &mut Vec<Event>,
    ) {
        let (kind, state, threshold) = (watch.kind, watch.state, watch.threshold);
        let subject = format!("task #{id}");
        let mission_held =
            mission.is_some_and(|m| m.is_paused() || m.halted.is_some() || m.closed());
        let gate_missing = watch.requires_gate && mission.is_some_and(|m| !m.has_gate());
        let pr_deferred = watch.requires_gate && self.has_open_pr(id);
        if threshold <= 0
            || task.state.as_deref() != Some(state)
            || mission_held
            || gate_missing
            || pr_deferred
        {
            self.clear_open(
                kind,
                &subject,
                &json!({
                    "task": id, "kind": kind, "state": task.state.as_deref(),
                    "reading_ms": now, "reason": "the task is no longer in the watched state",
                }),
                out,
            );
            return;
        }
        let Some(since) = (watch.since)(task) else {
            return;
        };
        let open = self.open_keys(kind, &subject);
        let gate = watch
            .requires_gate
            .then(|| self.gate_episode(id, since))
            .flatten();
        let key = gate.as_ref().map_or_else(
            || format!("{kind}:{id}:{since}"),
            |(job, _)| format!("{kind}:{id}:{since}:{job}"),
        );
        Self::clear_keys(
            open.into_iter().filter(|existing| existing != &key),
            &json!({
                "task": id, "kind": kind, "since_ms": since,
                "gate_job": gate.as_ref().map(|(job, _)| job), "reading_ms": now,
                "reason": if gate.is_some() {
                    "a gate run of the same episode started"
                } else {
                    "a new episode in the same state started"
                },
            }),
            out,
        );
        if (watch.requires_gate && self.running_gate(id, now).is_some())
            || now < since.saturating_add(threshold)
            || self.known.contains_key(&key)
        {
            return;
        }
        let waited_ms = now.saturating_sub(since);
        let command = restart_command(id);
        let mut evidence = json!({
            "task": id, "mission": task.mission, "agent_id": task.agent,
            "state": state, "since_ms": since, "waited_ms": waited_ms,
            "threshold_ms": threshold, "command": command, "reading_ms": now,
        });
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
        out.push(Event::fire(
            key,
            kind,
            subject,
            evidence,
            format!(
                "task #{id} has been in `{state}` for {} s (threshold {} s): {}; {action_hint}",
                waited_ms / 1000,
                threshold / 1000,
                watch.stalled_what,
            ),
        ));
    }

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
                    && row.evidence["task"].as_i64().is_none_or(|n| n == task)
            })
            .map(|(k, _)| k.clone())
            .collect();
        Self::clear_keys(
            open,
            &json!({"event_id": event_id, "record": record, "task": task, "task_state": state}),
            out,
        );
    }
}
