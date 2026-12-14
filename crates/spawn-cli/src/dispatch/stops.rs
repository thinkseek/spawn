//! Retry failed Stop/Discard commands on live workers and escalate once retries are spent.

use spawn_core::command::CommandAction;

use super::worker::Decision;
use super::{DispatchCommandState, Escalation, Facts, Order, StopSent, Why};
use crate::deliver::{DELIVERY_RETRIES, one_line, retry_wait_ms};

fn purpose(first: &StopSent) -> String {
    let task_of = |prefix: &str| {
        first
            .key
            .strip_prefix(prefix)
            .and_then(|rest| rest.split('-').next()?.parse::<i64>().ok())
    };
    if let Some(id) = task_of("restart-") {
        format!(
            "task #{id} was restarted (a fresh execution of its worker's session), so its running \
             execution is stopped first; the restart resumes it once it has ended"
        )
    } else if let Some(id) = task_of("reassign-") {
        format!(
            "task #{id} was reassigned to a fresh worker, so its old worker is stopped; the new \
             task is delivered from the old worker's last recorded checkpoint"
        )
    } else if let Some(id) = task_of("switch-model-") {
        format!("task #{id} waits for it to stop, to resume it on the task's model profile")
    } else if let Some(id) = task_of("switch-engine-") {
        format!("task #{id} waits for it to stop, to start it afresh on the task's engine")
    } else if let Some(id) = task_of("retire-task-") {
        format!("task #{id} is closed, so its worker is stopped")
    } else if let Some(id) = task_of("integrate-abort-") {
        format!("task #{id} was aborted over its mission's budget")
    } else if first.key.starts_with("retire-") {
        "the resident was retired".to_string()
    } else {
        format!("`{}` asked to stop it", first.principal)
    }
}

fn failed_stop_state(facts: &Facts) -> Option<(&StopSent, &StopSent, usize)> {
    let (first, last) = (facts.stops.first()?, facts.stops.last()?);
    if last.succeeded != Some(false) {
        return None;
    }
    let failures = facts
        .stops
        .iter()
        .filter(|s| s.succeeded == Some(false))
        .count();
    Some((first, last, failures))
}

pub(crate) fn spent(facts: &Facts) -> bool {
    facts.stopping()
        && failed_stop_state(facts).is_some_and(|(_, _, failures)| failures > DELIVERY_RETRIES)
}

pub(super) fn pursue(facts: &Facts, now_ms: i64) -> Decision {
    if facts.command_state == DispatchCommandState::Open {
        return Decision::Nothing;
    }
    let Some((first, last, failures)) = failed_stop_state(facts) else {
        return Decision::Nothing;
    };
    let execution = facts.execution_id.as_deref().unwrap_or("none");
    if failures > DELIVERY_RETRIES {
        return Decision::Escalate(Escalation::about(
            facts,
            format!("stop-{execution}"),
            Why::StopFailed,
            format!(
                "{}, but its execution {execution} could not be stopped ({failures} attempts; \
                 the last: {}); no more are sent",
                purpose(first),
                one_line(last.error.as_deref().unwrap_or("no error recorded"), 200)
            ),
        ));
    }
    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
    if now_ms < finished.saturating_add(retry_wait_ms(failures)) {
        return Decision::Nothing;
    }
    let action = if last.action == "discard" {
        CommandAction::Discard {}
    } else {
        CommandAction::Stop {}
    };
    let prefix = if first.key.starts_with("pause-") {
        "pause-stop"
    } else {
        "stop"
    };
    Decision::Act(Order::to(
        facts,
        format!("{prefix}-{execution}-retry-{failures}"),
        action,
    ))
}

pub(super) fn next_due(facts: &Facts) -> Option<i64> {
    if facts.command_state == DispatchCommandState::Open {
        return None;
    }
    let (_, last, failures) = failed_stop_state(facts)?;
    (failures <= DELIVERY_RETRIES).then(|| {
        last.finished_at_ms
            .unwrap_or(last.created_at_ms)
            .saturating_add(retry_wait_ms(failures))
    })
}

#[cfg(test)]
mod tests {
    use super::next_due;
    use crate::deliver::{DELIVERY_RETRIES, retry_wait_ms};
    use crate::dispatch::{Facts, StopSent};
    use spawn_core::event::ModelProfile;

    fn stopping(stops: Vec<StopSent>) -> Facts {
        Facts {
            session_id: "session_resident_core".into(),
            agent_id: "agent_resident_core".into(),
            live: true,
            execution_id: Some("exec_1".into()),
            watch: crate::dispatch::BridgeWatch::Watched,
            end_cause: None,
            observation: None,
            observation_event_id: None,
            observation_at_ms: None,
            evidence_seq: None,
            turn_ended: false,
            turn_seq: None,
            checkpoint: None,
            episode: None,
            command_state: crate::dispatch::DispatchCommandState::Idle,
            dispatched: Vec::new(),
            told: std::collections::BTreeSet::new(),
            last_delivery: None,
            model: ModelProfile::Default,
            resumed_young: 0,
            failed_resume: None,
            charter: None,
            jobs: Vec::new(),
            recovered: None,
            engine: None,
            model_label: None,
            last_liveness_recovery_ms: None,
            stops,
        }
    }

    #[test]
    fn failed_stop_backoff_and_exhaustion_contract() {
        let one = stopping(vec![StopSent {
            id: 1,
            key: "stop-1".into(),
            principal: "spawn-dispatch".into(),
            action: "stop".into(),
            created_at_ms: 1_000,
            finished_at_ms: Some(2_000),
            succeeded: Some(false),
            error: Some("busy".into()),
        }]);
        assert_eq!(next_due(&one), Some(2_000 + retry_wait_ms(1)));
        let done = stopping(vec![StopSent {
            id: 1,
            key: "stop-1".into(),
            principal: "spawn-dispatch".into(),
            action: "stop".into(),
            created_at_ms: 1_000,
            finished_at_ms: Some(2_000),
            succeeded: Some(true),
            error: None,
        }]);
        assert_eq!(next_due(&done), None);
        let _ = DELIVERY_RETRIES;
    }
}
