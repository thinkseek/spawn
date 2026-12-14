//! Reading facts against answers. The rules tier decides what the facts

use std::time::Duration;

use super::judge::{ExecutionPhase, JudgeInput, Judgement, TurnFact};
use super::{CONFIDENT, LIKELY, LONG_TOOL, QUIET_AFTER};
use crate::event::EndCause;
use crate::observation::{Ambiguity, Confidence, SemanticState, WaitReason};
use crate::screen::ScreenState;

/// What the rules tier concluded.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RulesVerdict {
    /// The facts settle the state.
    Certain {
        /// Decided state.
        state: SemanticState,
    },
    /// The facts leave several states open.
    Ambiguous {
        /// Why.
        ambiguity: Ambiguity,
        /// The rules' best guess, used when no model can answer.
        guess: SemanticState,
    },
}

/// The rules tier: decide what the facts settle, mark the rest ambiguous.
pub fn rules(input: &JudgeInput) -> RulesVerdict {
    match input.phase {
        ExecutionPhase::EndStalled(_) => RulesVerdict::Certain {
            state: SemanticState::Blocked,
        },
        ExecutionPhase::Running => live_execution(input),
        ExecutionPhase::NeverRan => RulesVerdict::Certain {
            state: SemanticState::Waiting,
        },
        ExecutionPhase::Ended { cause, .. } => ended_execution(cause, input),
    }
}

fn live_execution(input: &JudgeInput) -> RulesVerdict {
    use RulesVerdict::{Ambiguous, Certain};
    if input.permission_pending || input.screen == Some(ScreenState::Permission) {
        return Certain {
            state: SemanticState::Blocked,
        };
    }
    let quiet_for = |limit: Duration| {
        input
            .quiet_ms
            .is_some_and(|quiet| Duration::from_millis(quiet) >= limit)
    };
    let stalled_for = |limit: Duration| {
        input
            .progress_ms
            .or(input.quiet_ms)
            .is_some_and(|stalled| Duration::from_millis(stalled) >= limit)
    };
    if input.open_tools > 0 && stalled_for(LONG_TOOL) {
        return Ambiguous {
            ambiguity: Ambiguity::QuietLive,
            guess: SemanticState::Working,
        };
    }
    if input.open_tools > 0 || input.screen == Some(ScreenState::Busy) {
        return Certain {
            state: SemanticState::Working,
        };
    }
    if input.turn == Some(TurnFact::Failed) || input.screen == Some(ScreenState::Error) {
        return Ambiguous {
            ambiguity: Ambiguity::EngineError,
            guess: SemanticState::Working,
        };
    }
    if waits_on_own_job(input) {
        return Certain {
            state: SemanticState::Working,
        };
    }
    if at_prompt(input) {
        return Ambiguous {
            ambiguity: Ambiguity::TurnStoppedIdle,
            guess: SemanticState::Waiting,
        };
    }
    if quiet_for(QUIET_AFTER) {
        return Ambiguous {
            ambiguity: Ambiguity::QuietLive,
            guess: SemanticState::Working,
        };
    }
    Certain {
        state: SemanticState::Working,
    }
}

fn at_prompt(input: &JudgeInput) -> bool {
    input.turn == Some(TurnFact::Stopped) || input.screen == Some(ScreenState::Ready)
}

pub(super) fn waits_on_own_job(input: &JudgeInput) -> bool {
    input.phase == ExecutionPhase::Running
        && !input.permission_pending
        && input.open_tools == 0
        && input.open_jobs > 0
        && input.turn != Some(TurnFact::Failed)
        && !matches!(
            input.screen,
            Some(ScreenState::Busy | ScreenState::Error | ScreenState::Permission)
        )
        && at_prompt(input)
}

fn ended_execution(cause: EndCause, input: &JudgeInput) -> RulesVerdict {
    use RulesVerdict::{Ambiguous, Certain};
    match cause {
        EndCause::Stopped => Certain {
            state: SemanticState::Completed,
        },
        EndCause::Exited => Ambiguous {
            ambiguity: Ambiguity::ExitedOnItsOwn,
            guess: if exited_failing(input) {
                SemanticState::Blocked
            } else {
                SemanticState::Completed
            },
        },
        EndCause::Lost => Ambiguous {
            ambiguity: Ambiguity::Lost,
            guess: SemanticState::Unknown,
        },
    }
}

pub(super) fn exited_failing(input: &JudgeInput) -> bool {
    matches!(
        input.phase,
        ExecutionPhase::Ended {
            exit_code: Some(code),
            ..
        } if code != 0
    )
}

/// Why a session in `state` waits, as far as the facts tell.
pub fn wait_reason(state: SemanticState, input: &JudgeInput) -> Option<WaitReason> {
    match state {
        SemanticState::Blocked if input.permission_pending => {
            Some(WaitReason::WaitingForUserPermission)
        }
        SemanticState::Waiting => {
            let truly_waiting = !input.phase.is_live()
                || (!input.permission_pending
                    && input.open_tools == 0
                    && input.screen != Some(ScreenState::Busy)
                    && at_prompt(input));
            truly_waiting.then_some(WaitReason::WaitingForUserInput)
        }
        SemanticState::Working if waits_on_own_job(input) => {
            Some(WaitReason::WaitingForBackgroundJob)
        }
        _ => None,
    }
}

fn index_of(state: SemanticState) -> Option<usize> {
    SemanticState::ALL
        .iter()
        .position(|candidate| *candidate == state)
}

fn weight(probabilities: &[f64; 5], state: SemanticState) -> f64 {
    index_of(state).map_or(0.0, |index| probabilities[index].max(0.0))
}

/// Narrow a model answer to the states the facts allow.
pub fn narrow(
    ambiguity: Ambiguity,
    guess: SemanticState,
    judgement: &Judgement,
) -> (SemanticState, Confidence) {
    let allowed = ambiguity.allowed();
    let Some(probabilities) = &judgement.probabilities else {
        return if allowed.contains(&judgement.state) {
            (judgement.state, judgement.confidence)
        } else {
            (guess, Confidence::ZERO)
        };
    };
    let weight = |state: SemanticState| weight(probabilities, state);
    let total: f64 = allowed.iter().map(|state| weight(*state)).sum();
    if total > 0.0 {
        let best = allowed
            .iter()
            .copied()
            .max_by(|left, right| {
                weight(*left)
                    .total_cmp(&weight(*right))
                    .then_with(|| (*left == guess).cmp(&(*right == guess)))
            })
            .unwrap_or(guess);
        let confidence = Confidence::new(weight(best) / total).unwrap_or(Confidence::ZERO);
        return (best, confidence);
    }
    (guess, Confidence::ZERO)
}

/// Why an observation should draw a person's or a higher tier's eye, in one
pub fn attention_reason(
    ambiguity: Option<Ambiguity>,
    state: SemanticState,
    confidence: Confidence,
    judgement: &Judgement,
) -> Option<&'static str> {
    match state {
        SemanticState::Blocked => return Some("blocked"),
        SemanticState::Unknown => return Some("unknown"),
        _ => {}
    }
    if judgement.needs_human.is_some_and(|value| value >= LIKELY) {
        return Some("needs_human");
    }
    if judgement.stuck.is_some_and(|value| value >= LIKELY) {
        return Some("stuck");
    }
    let Some(probabilities) = &judgement.probabilities else {
        return (confidence.value() < CONFIDENT).then_some("low_confidence");
    };
    let allowed = ambiguity.map_or(&SemanticState::ALL[..], Ambiguity::allowed);
    let weight = |state: &SemanticState| weight(probabilities, *state);
    let total: f64 = allowed.iter().map(weight).sum();
    let everything: f64 = SemanticState::ALL.iter().map(weight).sum();
    if total <= 0.0 || total < everything * LIKELY {
        return Some("disagreement");
    }
    let risky: f64 = allowed
        .iter()
        .filter(|state| matches!(state, SemanticState::Blocked | SemanticState::Unknown))
        .map(weight)
        .sum();
    (risky / total >= LIKELY).then_some("risky")
}

pub(super) fn fold_completed(judgement: &Judgement) -> Judgement {
    let index = |state: SemanticState| index_of(state).unwrap_or(0);
    let mut folded = *judgement;
    if let Some(probabilities) = &mut folded.probabilities {
        let (waiting, completed) = (
            index(SemanticState::Waiting),
            index(SemanticState::Completed),
        );
        probabilities[waiting] += probabilities[completed];
        probabilities[completed] = 0.0;
    }
    if folded.state == SemanticState::Completed {
        folded.state = SemanticState::Waiting;
    }
    folded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_execution_without_prompt_never_gets_waiting_for_user_input() {
        let active = JudgeInput {
            agent_id: "agent_a".into(),
            session_id: "session_a".into(),
            engine: Some("claude".into()),
            phase: ExecutionPhase::Running,
            open_tools: 1,
            open_jobs: 0,
            oldest_job_ms: None,
            last_tool: Some("bash".into()),
            permission_pending: false,
            screen: Some(ScreenState::Busy),
            turn: None,
            last_error: None,
            evidence_seq: crate::event::SessionSeq(1),
            ambiguity: Some(Ambiguity::QuietLive),
            quiet_ms: Some(150_000),
            progress_ms: Some(150_000),
            task: None,
            screen_tail: None,
            reply: None,
            perpetual: false,
        };
        assert_eq!(wait_reason(SemanticState::Waiting, &active), None);

        let idle_at_prompt = JudgeInput {
            open_tools: 0,
            screen: Some(ScreenState::Ready),
            turn: Some(TurnFact::Stopped),
            ..active.clone()
        };
        assert_eq!(
            wait_reason(SemanticState::Waiting, &idle_at_prompt),
            Some(WaitReason::WaitingForUserInput)
        );
    }

    #[test]
    fn waits_on_own_job_requires_clean_prompt_with_open_jobs() {
        let base = JudgeInput {
            agent_id: "agent_a".into(),
            session_id: "session_a".into(),
            engine: Some("agy".into()),
            phase: ExecutionPhase::Running,
            open_tools: 0,
            open_jobs: 1,
            oldest_job_ms: Some(1_000),
            last_tool: Some("run_command".into()),
            permission_pending: false,
            screen: Some(ScreenState::Ready),
            turn: Some(TurnFact::Stopped),
            last_error: None,
            evidence_seq: crate::event::SessionSeq(1),
            ambiguity: None,
            quiet_ms: Some(1_000),
            progress_ms: Some(1_000),
            task: None,
            screen_tail: None,
            reply: None,
            perpetual: false,
        };
        assert!(waits_on_own_job(&base));
        assert!(!waits_on_own_job(&JudgeInput {
            open_jobs: 0,
            ..base.clone()
        }));
        assert!(!waits_on_own_job(&JudgeInput {
            open_tools: 1,
            ..base.clone()
        }));
        assert!(!waits_on_own_job(&JudgeInput {
            screen: Some(ScreenState::Busy),
            ..base.clone()
        }));
        assert!(!waits_on_own_job(&JudgeInput {
            turn: Some(TurnFact::Failed),
            ..base
        }));
    }
}
