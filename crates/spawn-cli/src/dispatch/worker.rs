//! Per-worker decision ladder: one-resume rule, guarded nudge, and escalation.

use spawn_core::bridge::MAY_HAVE_TYPED;
use spawn_core::command::CommandAction;
use spawn_core::observation::{Ambiguity, Observation, SemanticState, WaitReason};

use super::{DispatchCommandState, Escalation, Facts, Order, Sent, Why};

pub(super) const NUDGES_PER_HOUR: usize = 3;
const NUDGE_CONFIDENCE: f64 = 0.7;
const NUDGE_NEEDS_HUMAN: f64 = 0.2;
const NUDGE_STUCK: f64 = 0.5;
const NUDGE_KEY_PREFIX: &str = "dispatch-nudge-";
const NUDGE_RETRIES: usize = 2;
pub(super) const RECOVERY_COOLDOWN_MS: i64 = 120_000;
const HOUR_MS: i64 = 3_600_000;

pub(crate) const IDLE_DRAIN_GUIDANCE: &str = "Before settling at your idle prompt, finish or \
     durably record every sub-resource you opened: reclaim the git worktrees and local branches \
     you created once their commits are merged or recorded, stop the temporary PostgreSQL \
     clusters and databases you started through their own cleanup, and end or hand off the \
     subagents and PR/CI watchers you launched. Reclaim through Spawn's commands and sweeps; never \
     `rm -rf` a path you did not create and never delete data. If anything stays open, write a \
     durable follow-up (`spawn follow-up set --session <your session> --key <unique key> --in \
     <ms> --note <what remains, where, and the next step>`, or a `.spawn/follow-ups/` note) so \
     the residue has an owner and a next step; do not leave it silently dangling.";

pub(super) enum Decision {
    Nothing,
    Act(Order),
    Escalate(Escalation),
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_string(), |v| format!("{:.0}%", v * 100.0))
}

fn describe(obs: &Observation) -> String {
    let mut parts = vec![format!(
        "{} by {} ({:.0}%)",
        obs.state.key(),
        obs.judge,
        obs.confidence.value() * 100.0
    )];
    if let Some(amb) = obs.ambiguity {
        parts.push(format!("rules could not decide: {amb:?}"));
    }
    if obs.needs_human.is_some() || obs.stuck.is_some() {
        parts.push(format!(
            "needs_human {} stuck {}",
            percent(obs.needs_human),
            percent(obs.stuck)
        ));
    }
    if obs.reason == Some(WaitReason::JudgeUnavailable) {
        parts.push("Jev unreachable, rules' guess".to_string());
    }
    parts.join("; ")
}

fn nudgeable(obs: &Observation) -> bool {
    obs.judge == "jev"
        && obs.state == SemanticState::Waiting
        && obs.ambiguity == Some(Ambiguity::TurnStoppedIdle)
        && !obs.attention
        && obs.confidence.value() >= NUDGE_CONFIDENCE
        && obs.needs_human.is_some_and(|v| v <= NUDGE_NEEDS_HUMAN)
        && obs.stuck.is_none_or(|v| v < NUDGE_STUCK)
}

fn resume_lost(facts: &Facts) -> Decision {
    let execution = facts.execution_id.as_deref().unwrap_or("none");
    if let Some(failed) = &facts.failed_resume {
        let mut esc = Escalation::about(
            facts,
            format!("resume-{}", failed.execution_id),
            Why::ResumeFailed,
            format!(
                "engine was lost and its automatic resume (command {}, execution {}) ended lost \
                 before its engine became ready: {}; not resumed again",
                failed
                    .command_id
                    .map_or_else(|| "-".to_string(), |id| id.to_string()),
                failed.execution_id,
                crate::deliver::one_line(failed.why(), 300)
            ),
        );
        esc.since_ms = failed.ended_at_ms.or(esc.since_ms);
        return Decision::Escalate(esc);
    }
    if facts.resumed_young > 0 {
        return Decision::Escalate(Escalation::about(
            facts,
            format!("resume-{execution}"),
            Why::ResumeFailed,
            "engine was lost again within a minute of its automatic resume".to_string(),
        ));
    }
    let key = format!("dispatch-resume-{execution}");
    match facts.sent(&key) {
        None => Decision::Act(Order::to(
            facts,
            key,
            CommandAction::Resume {
                prompt: Some(
                    "Spawn restarted your engine after it was lost. Check where you were and \
                     continue your task."
                        .to_string(),
                ),
                model: None,
            },
        )),
        Some(r) if r.succeeded == Some(false) => Decision::Escalate(Escalation::about(
            facts,
            format!("resume-{execution}"),
            Why::ResumeFailed,
            "engine was lost and the automatic resume failed".to_string(),
        )),
        Some(_) => Decision::Nothing,
    }
}

fn reached(sent: &Sent) -> bool {
    reached_with(sent.succeeded, sent.error.as_deref())
}

pub(crate) fn reached_with(succeeded: Option<bool>, error: Option<&str>) -> bool {
    succeeded != Some(false) || error.is_some_and(|e| e.contains(MAY_HAVE_TYPED))
}

fn nudges_this_hour(facts: &Facts, now_ms: i64) -> usize {
    facts
        .dispatched
        .iter()
        .filter(|s| {
            s.key.starts_with(NUDGE_KEY_PREFIX)
                && reached(s)
                && now_ms.saturating_sub(s.created_at_ms) < HOUR_MS
        })
        .count()
}

pub(super) fn due_in(facts: &Facts, now_ms: i64) -> Option<i64> {
    if !facts.live
        || facts.command_state == DispatchCommandState::Open
        || !nudgeable(facts.current_observation()?)
    {
        return None;
    }
    let recovery_left = facts
        .last_liveness_recovery_ms
        .map(|at| {
            at.saturating_add(RECOVERY_COOLDOWN_MS)
                .saturating_sub(now_ms)
        })
        .filter(|&left| left > 0);
    let hourly_left = facts
        .dispatched
        .iter()
        .filter(|s| s.key.starts_with(NUDGE_KEY_PREFIX) && reached(s))
        .map(|s| {
            s.created_at_ms
                .saturating_add(HOUR_MS)
                .saturating_sub(now_ms)
        })
        .filter(|&left| left > 0)
        .min();
    match (recovery_left, hourly_left) {
        (Some(r), Some(h)) => Some(r.max(h)),
        (Some(r), None) => Some(r),
        (None, h) if nudges_this_hour(facts, now_ms) >= NUDGES_PER_HOUR => h,
        _ => None,
    }
}

fn continue_order(facts: &Facts, key: String) -> Decision {
    Decision::Act(Order::to(
        facts,
        key,
        CommandAction::Input {
            text: "continue".to_string(),
            tags: Vec::new(),
        },
    ))
}

fn nudge(facts: &Facts, obs: &Observation, now_ms: i64) -> Decision {
    if facts
        .last_liveness_recovery_ms
        .is_some_and(|at| now_ms.saturating_sub(at) < RECOVERY_COOLDOWN_MS)
    {
        return Decision::Nothing;
    }
    let episode = facts.episode.unwrap_or(0);
    let judged_at = facts.observation_at_ms.unwrap_or(0);
    let key = format!("{NUDGE_KEY_PREFIX}{}-{episode}", facts.session_id);
    let retry = format!("{key}-retry-");
    let attempts: Vec<&Sent> = facts
        .dispatched
        .iter()
        .filter(|s| s.key == key || s.key.starts_with(&retry))
        .collect();
    let judged_after = |s: &Sent| s.finished_at_ms.is_some_and(|done| judged_at > done);
    match attempts.last().copied() {
        None if nudges_this_hour(facts, now_ms) < NUDGES_PER_HOUR => continue_order(facts, key),
        None => Decision::Escalate(Escalation::about(
            facts,
            format!("nudges-{episode}"),
            Why::NudgeFailed,
            format!(
                "stopped again; nudge limit of {NUDGES_PER_HOUR}/hour reached ({})",
                describe(obs)
            ),
        )),
        Some(sent) if reached(sent) && judged_after(sent) => Decision::Escalate(Escalation::about(
            facts,
            format!("nudge-{episode}"),
            Why::NudgeFailed,
            format!("stopped again after `continue` ({})", describe(obs)),
        )),
        Some(sent) if !reached(sent) && judged_after(sent) => {
            if attempts.len() > NUDGE_RETRIES {
                return Decision::Escalate(Escalation::about(
                    facts,
                    format!("nudge-{episode}"),
                    Why::NudgeFailed,
                    format!(
                        "`continue` could not be typed in {} attempts (the last: {}); it is \
                         still idle ({})",
                        attempts.len(),
                        crate::deliver::one_line(sent.error.as_deref().unwrap_or("no error"), 200),
                        describe(obs)
                    ),
                ));
            }
            continue_order(facts, format!("{retry}{}", attempts.len()))
        }
        Some(_) => Decision::Nothing,
    }
}

pub(super) fn decide_worker(facts: &Facts, now_ms: i64) -> Decision {
    if facts.command_state == DispatchCommandState::Open {
        return Decision::Nothing;
    }
    if !facts.live
        && facts.recovered.is_none()
        && facts.end_cause.as_deref() == Some("lost")
        && facts.agent_id.starts_with("agent_worker_")
    {
        return resume_lost(facts);
    }
    let Some(obs) = facts.current_observation() else {
        return Decision::Nothing;
    };
    if facts.live && nudgeable(obs) {
        return nudge(facts, obs, now_ms);
    }
    if obs.attention {
        let id = facts.observation_event_id.map_or_else(
            || format!("seq-{}", obs.based_on_seq.0),
            |id| id.to_string(),
        );
        return Decision::Escalate(Escalation::about(facts, id, Why::Attention, describe(obs)));
    }
    let ep = facts.episode.unwrap_or(0);
    if facts.live && obs.ambiguity == Some(Ambiguity::TurnStoppedIdle) {
        let (why, line) = if obs.state == SemanticState::Completed {
            (Why::Completed, "finished its task")
        } else {
            (Why::Idle, "stopped at its prompt")
        };
        return Decision::Escalate(Escalation::about(
            facts,
            format!("idle-{ep}"),
            why,
            format!("{line} ({})", describe(obs)),
        ));
    }
    if !facts.live
        && obs.state == SemanticState::Completed
        && facts.end_cause.as_deref() != Some("stopped")
    {
        return Decision::Escalate(Escalation::about(
            facts,
            format!("done-{ep}"),
            Why::Completed,
            format!("execution ended, task finished ({})", describe(obs)),
        ));
    }
    Decision::Nothing
}
