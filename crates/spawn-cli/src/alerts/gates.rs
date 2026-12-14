//! Remote gate ledger integration for `task_gate_wait_stalled` (#742).

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, GateJob, Monitor};

pub(super) const GATE_JOB_WINDOW_MS: i64 = 7 * 86_400_000;

impl Monitor {
    pub(super) fn seed_gate_episodes(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            if let Some((task, job, at)) = gate_episode(row) {
                self.remember_gate_episode(task, job, at);
            }
        }
    }

    pub(super) fn read_gates(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        match store.alert_gate_jobs(now.saturating_sub(GATE_JOB_WINDOW_MS)) {
            Ok(jobs) => self.gates(&jobs, now, out),
            Err(error) => lines.push(format!("alerts: the remote gate jobs: {error}")),
        }
    }

    pub(super) fn gates(&mut self, jobs: &Value, now: i64, out: &mut Vec<Event>) {
        self.gate_jobs.clear();
        for row in jobs.as_array().into_iter().flatten() {
            if let (Some(task), Some(job)) = (row["task"].as_i64(), GateJob::from_value(row)) {
                self.gate_jobs.entry(task).or_default().push(job);
            }
        }
        for (task, jobs) in &self.gate_jobs {
            let Some(running) = jobs
                .iter()
                .filter(|j| j.running(now))
                .max_by_key(|j| j.leased_at_ms)
            else {
                continue;
            };
            self.clear_open(
                "task_gate_wait_stalled",
                &format!("task #{task}"),
                &json!({
                    "task": task, "kind": "task_gate_wait_stalled",
                    "gate_job": running.job, "gate_state": running.state,
                    "node_id": running.node_id, "leased_at_ms": running.leased_at_ms,
                    "lease_expires_ms": running.lease_expires_ms,
                    "timeout_ms": running.timeout_ms, "reading_ms": now,
                    "reason": "a remote gate holds the task and is still judging it",
                }),
                out,
            );
        }
    }
}

fn gate_episode(row: &Value) -> Option<(i64, String, i64)> {
    if row["kind"].as_str() != Some("task_gate_wait_stalled") {
        return None;
    }
    let mut parts = row["key"].as_str()?.split(':');
    parts.next()?;
    let task: i64 = parts.next()?.parse().ok()?;
    parts.next()?;
    let key_job = parts.next();
    let cleared_job = row["cleared_evidence"]["gate_job"].as_str();
    let evidence_job = row["evidence"]["gate_job"].as_str();
    let cleared = row["state"].as_str() != Some("open");
    let job = if cleared {
        cleared_job.or(key_job).or(evidence_job)
    } else {
        key_job.or(cleared_job).or(evidence_job)
    }?
    .to_string();
    let fired_at = row["fired_at_ms"].as_i64().unwrap_or(0);
    let at = if cleared {
        row["cleared_at_ms"].as_i64().unwrap_or(0).max(fired_at)
    } else {
        fired_at
    };
    Some((task, job, at))
}
