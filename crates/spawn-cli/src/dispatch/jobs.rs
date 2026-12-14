//! A worker waiting on its own background job is working, not idle
//! (docs/fleet-architecture.md §2.2, "Waiting on its own job").
//!
//! Claude Code wakes an agent when a job it started in the background (a
//! Bash call with `run_in_background`, or one moved there; a Monitor; an
//! Agent launched in the background, or resumed by a message) reports. The Bridge records the jobs from the transcript (`job.started`,
//! `job.ended`; an execution's end closes the ones still open), and the
//! rules settle a turn that stopped while one is open as WORKING
//! (`WaitReason::WaitingForBackgroundJob`), with no model call: no
//! attention, no idle item and no nudge for it ([`super::worker`]), and its
//! task's `activity` step is not stalled ([`super::stall`]).
//!
//! What may still need someone is a job that runs too long (a hung test, a
//! watch that never ends): a job open for its bound (`SPAWN_STALL_JOB_SECS`,
//! 7200 s; a Monitor expires by itself within an hour) or longer is
//! escalated once, about its worker, tagged `<session>
//! job-<execution>-<job>-<start record>` (an Agent resumed under its id is
//! a new run, with a start record and a bound of its own). Told once, it
//! stays told while the job is open,
//! and it is the only item about it: the task's `activity` step stays quiet
//! while the worker waits on the job. Its age is on the database's clock
//! (the facts' `age_ms`). It is an item, never an action: stopping the job
//! or the worker is the supervisor's decision.

use std::collections::BTreeSet;

use super::stall::took;
use super::{Escalation, Facts, Job, Why, is_worker};

/// What the worker of `facts` is doing while `job` runs.
fn worker_line(facts: &Facts) -> String {
    if facts.waits_on_own_job() {
        return "its worker waits on it at its prompt (judged WORKING by the rules); Claude \
                Code wakes it when the job reports"
            .to_string();
    }
    facts.current_observation().map_or_else(
        || "its worker has no judgement covering its latest fact".to_string(),
        |observation| {
            format!(
                "its worker is judged {} by {}",
                observation.state.key(),
                observation.judge
            )
        },
    )
}

/// One job, for a line: `bash b8w03og7k`.
fn named(job: &Job) -> String {
    format!("{} {}", job.kind, job.id)
}

/// When the dispatcher's next step is due for a background job it has not
/// escalated yet: the earliest time a job open for less than `bound_ms`
/// reaches its bound, on the database's clock (the facts' `age_ms` is that
/// clock's age of the job). A job whose item the supervisor was told waits
/// for no time: told once, it stays told while it runs.
pub(crate) fn next_due(rows: &[Facts], bound_ms: i64) -> Option<i64> {
    let empty = BTreeSet::new();
    let told = rows
        .iter()
        .find(|facts| facts.session_id == crate::supervise::SUPERVISOR_SESSION)
        .map_or(&empty, |facts| &facts.told);
    let mut due: Option<i64> = None;
    for facts in rows.iter().filter(|facts| is_worker(facts) && facts.live) {
        let execution = facts.execution_id.as_deref().unwrap_or("none");
        for job in facts.jobs.iter().filter(|job| job.age_ms < bound_ms) {
            if told.contains(&format!(
                "{} job-{execution}-{}-{}",
                facts.session_id, job.id, job.event_id
            )) {
                continue;
            }
            let at = job.started_at_ms.saturating_add(bound_ms);
            due = Some(due.map_or(at, |known: i64| known.min(at)));
        }
    }
    due
}

/// The escalations for the background jobs in `rows` open for `bound_ms`
/// or longer: one per job, about its worker, as of the record that started
/// it.
pub(crate) fn items(rows: &[Facts], bound_ms: i64) -> Vec<Escalation> {
    let mut items = Vec::new();
    for facts in rows.iter().filter(|facts| is_worker(facts) && facts.live) {
        let execution = facts.execution_id.as_deref().unwrap_or("none");
        for job in facts.jobs.iter().filter(|job| job.age_ms >= bound_ms) {
            let others: Vec<String> = facts
                .jobs
                .iter()
                .filter(|other| other.id != job.id)
                .map(|other| format!("{} ({})", named(other), took(other.age_ms)))
                .collect();
            let others = if others.is_empty() {
                String::new()
            } else {
                format!("; also open: {}", others.join(", "))
            };
            items.push(Escalation {
                session_id: facts.session_id.clone(),
                id: format!("job-{execution}-{}-{}", job.id, job.event_id),
                why: Why::BackgroundJob,
                line: format!(
                    "a background job has run for {} (bound {}): {}, started by record {} in \
                     execution {execution}; {}{others}",
                    took(job.age_ms),
                    took(bound_ms),
                    named(job),
                    job.event_id,
                    worker_line(facts),
                ),
                since_ms: Some(job.started_at_ms),
            });
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use spawn_core::event::{ModelProfile, SessionSeq};
    use spawn_core::observation::{Confidence, Observation, SemanticState, WaitReason};
    use std::collections::BTreeSet;

    use super::items;
    use crate::dispatch::{Facts, Job, Why};

    const NOW: i64 = 50_000_000;
    const HOUR: i64 = 3_600_000;

    fn worker_with_job(obs: Observation, jobs: Vec<Job>) -> Facts {
        Facts {
            session_id: "session_worker_gate".into(),
            agent_id: "agent_worker_gate".into(),
            live: true,
            execution_id: Some("exec_1".into()),
            watch: crate::dispatch::BridgeWatch::Watched,
            end_cause: None,
            observation: Some(obs),
            observation_event_id: Some(10),
            observation_at_ms: Some(NOW - 1_000),
            evidence_seq: Some(20),
            episode: Some(1),
            stops: Vec::new(),
            command_state: crate::dispatch::DispatchCommandState::Idle,
            dispatched: Vec::new(),
            told: BTreeSet::new(),
            last_delivery: None,
            model: ModelProfile::Default,
            resumed_young: 0,
            failed_resume: None,
            turn_ended: true,
            turn_seq: None,
            checkpoint: None,
            charter: None,
            jobs,
            recovered: None,
            engine: None,
            model_label: None,
            last_liveness_recovery_ms: None,
        }
    }

    #[test]
    fn background_job_bound_and_escalation_contract() {
        let obs = Observation::basic(
            SemanticState::Working,
            Some(WaitReason::WaitingForBackgroundJob),
            SessionSeq(20),
            Confidence::new(1.0).unwrap(),
            "rules",
        );
        let fresh = Job {
            id: "j1".into(),
            kind: "bash".into(),
            event_id: 1,
            started_at_ms: NOW - HOUR + 1,
            age_ms: HOUR - 1,
        };
        assert!(items(&[worker_with_job(obs.clone(), vec![fresh])], HOUR).is_empty());

        let overdue = Job {
            id: "j2".into(),
            kind: "bash".into(),
            event_id: 2,
            started_at_ms: NOW - HOUR,
            age_ms: HOUR,
        };
        let esc = items(&[worker_with_job(obs, vec![overdue])], HOUR);
        assert_eq!((esc.len(), esc[0].why), (1, Why::BackgroundJob));
        assert!(esc[0].id.contains("j2"));
    }
}
