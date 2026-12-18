//! Task alerts: `task_state` notices and retiring legacy `task_stalled` alerts.

use serde_json::{Value, json};

use super::missions::apply_cancel;
use super::state::{Event, Monitor, Task};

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

    pub(super) fn clear_retired_task_stalls(&self, now: i64, out: &mut Vec<Event>) {
        let retired: Vec<String> = self
            .known
            .iter()
            .filter(|(_, row)| {
                row.open()
                    && matches!(
                        row.kind.as_str(),
                        "task_stalled" | "task_revise_stalled" | "task_gate_wait_stalled"
                    )
            })
            .map(|(k, _)| k.clone())
            .collect();
        Self::clear_keys(
            retired,
            &json!({"reading_ms": now, "reason": "stalled alert kind retired"}),
            out,
        );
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
