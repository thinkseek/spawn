//! Escalate live worker background jobs running past `SPAWN_STALL_JOB_SECS`.

use std::collections::BTreeSet;

use super::stall::took;
use super::{Escalation, Facts, Job, Why, is_worker, min_due};

fn worker_line(facts: &Facts) -> String {
    if facts.waits_on_own_job() {
        return "its worker waits on it at its prompt (judged WORKING by the rules); Claude Code \
                wakes it when the job reports"
            .to_string();
    }
    facts.current_observation().map_or_else(
        || "its worker has no judgement covering its latest fact".to_string(),
        |o| format!("its worker is judged {} by {}", o.state.key(), o.judge),
    )
}

fn named(job: &Job) -> String {
    format!("{} {}", job.kind, job.id)
}

pub(crate) fn next_due(rows: &[Facts], bound_ms: i64) -> Option<i64> {
    let empty = BTreeSet::new();
    let told = rows
        .iter()
        .find(|f| f.session_id == crate::supervise::SUPERVISOR_SESSION)
        .map_or(&empty, |f| &f.told);
    let mut due = None;
    for facts in rows.iter().filter(|f| is_worker(f) && f.live) {
        let execution = facts.execution_id.as_deref().unwrap_or("none");
        for job in facts.jobs.iter().filter(|j| j.age_ms < bound_ms) {
            if !told.contains(&format!(
                "{} job-{execution}-{}-{}",
                facts.session_id, job.id, job.event_id
            )) {
                min_due(&mut due, job.started_at_ms.saturating_add(bound_ms));
            }
        }
    }
    due
}

pub(crate) fn items(rows: &[Facts], bound_ms: i64) -> Vec<Escalation> {
    let mut items = Vec::new();
    for facts in rows.iter().filter(|f| is_worker(f) && f.live) {
        let execution = facts.execution_id.as_deref().unwrap_or("none");
        for job in facts.jobs.iter().filter(|j| j.age_ms >= bound_ms) {
            let others: Vec<String> = facts
                .jobs
                .iter()
                .filter(|o| o.id != job.id)
                .map(|o| format!("{} ({})", named(o), took(o.age_ms)))
                .collect();
            let others = if others.is_empty() {
                String::new()
            } else {
                format!("; also open: {}", others.join(", "))
            };
            items.push(Escalation::new(
                facts.session_id.clone(),
                format!("job-{execution}-{}-{}", job.id, job.event_id),
                Why::BackgroundJob,
                format!(
                    "a background job has run for {} (bound {}): {}, started by record {} in \
                     execution {execution}; {}{others}",
                    took(job.age_ms),
                    took(bound_ms),
                    named(job),
                    job.event_id,
                    worker_line(facts),
                ),
                Some(job.started_at_ms),
            ));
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
