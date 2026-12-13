//! #742: the remote gate a reported task waits on. A gate's verdict is a
//! `task.gated` record and the fold reads no other gate record, so while a
//! remote gate runs the `task_gate_wait_stalled` watch used to see only
//! silence: the home page, `/api/alerts` and `spawn alerts --once --json`
//! (which ops-patrol reads) all read this one fold, so none could tell a
//! judging gate from a task nobody picks up. The gate ledger (`spawn_remote_jobs`) is the record of that
//! run: a gate job in `leased` with an unexpired lease and inside its own
//! `timeout_s` is a gate being judged, not a task nobody picks up.
//!
//! The episode is keyed by the task's reported entry and the last gate job
//! leased in it (`task_gate_wait_stalled:<task>:<since>[:<job>]`): the
//! store refuses a second `alert.fired` for a key ever, so a gate that
//! clears the alert and then dies without a verdict must alert again under
//! a key of its own. The job id comes from the ledger reading, and, once
//! the ledger has swept the job, from the alert row's own evidence
//! (`gate_job`), so a restarted loop composes the same key.

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::state::{Event, GateJob, Monitor};

/// How far back the step reads the gate ledger: longer than the 130-minute
/// gate-wait threshold and the 120-minute gate wall clock, so every job of
/// the episode is there after a restart. A job swept after this is read
/// from the alert's own evidence ([`super::state::Row::gate_episode`]).
pub(super) const GATE_JOB_WINDOW_MS: i64 = 7 * 86_400_000;

impl Monitor {
    /// Seed each task's gate episode from the alert rows a fresh loop read
    /// back (`alert_rows`): the job its key names, or the one its clear
    /// named, whichever is newer. The ledger's sweep forgets the row, the
    /// alert table does not.
    pub(super) fn seed_gate_episodes(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            let Some((task, job, at)) = gate_episode(row) else {
                continue;
            };
            self.remember_gate_episode(task, job, at);
        }
    }

    /// Read the gate ledger and decide (#742): a live gate for a task with
    /// an open `task_gate_wait_stalled` clears it, naming the job, so all
    /// three entry points stop calling the task a stall needing a restart
    /// while the gate it waits on is judging.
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

    /// One reading of the ledger as `alert_gate_jobs` returns it
    /// (`[{task, job, state, enqueued_at_ms, leased_at_ms, lease_expires_ms,
    /// timeout_ms}]`), replacing the last. A task's running gate closes its
    /// open gate-wait alert: the task waits on a gate that is judging it,
    /// which is no stall. A gate whose lease is gone, expired or outside
    /// its own timeout is not running, and the next bound still alerts.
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
                .filter(|job| job.running(now))
                .max_by_key(|job| job.leased_at_ms)
            else {
                continue;
            };
            let subject = format!("task #{task}");
            for key in self.open_keys("task_gate_wait_stalled", &subject) {
                out.push(Event::Clear {
                    key,
                    evidence: json!({
                        "task": task,
                        "kind": "task_gate_wait_stalled",
                        "gate_job": running.job,
                        "gate_state": running.state,
                        "node_id": running.node_id,
                        "leased_at_ms": running.leased_at_ms,
                        "lease_expires_ms": running.lease_expires_ms,
                        "timeout_ms": running.timeout_ms,
                        "reading_ms": now,
                        "reason": "a remote gate holds the task and is still judging it",
                    }),
                });
            }
        }
    }
}

/// The gate job one `task_gate_wait_stalled` alert row names, and when it was
/// the episode's: the job a suffixed key fired for, else the one its clear
/// named. `None` for another kind, or a row of an episode no gate had run in.
///
/// A cleared row's key suffix names the run the alert originally fired under
/// (`J0`), while `cleared_evidence.gate_job` names the newer gate that
/// actually cleared it (`J1`). After a restart the episode must follow the
/// clearing gate, so for a cleared row the clear evidence wins over the suffix
/// (the ledger is authoritative while it still lists the task; this hint is
/// what remains once the ledger has swept).
fn gate_episode(row: &Value) -> Option<(i64, String, i64)> {
    if row["kind"].as_str() != Some("task_gate_wait_stalled") {
        return None;
    }
    let key = row["key"].as_str()?;
    let mut parts = key.split(':');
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
    let cleared_at = row["cleared_at_ms"].as_i64().unwrap_or(0);
    let fired_at = row["fired_at_ms"].as_i64().unwrap_or(0);
    let at = if cleared {
        cleared_at.max(fired_at)
    } else {
        fired_at
    };
    Some((task, job, at))
}
