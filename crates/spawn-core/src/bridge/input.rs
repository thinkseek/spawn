//! Inputs: typed on a ready pane, or waiting for one.

use std::thread::sleep;

use super::active::Active;
use super::input_rules::{MAY_HAVE_TYPED, PANE_NOT_READY, Untyped, untyped_because, waits};
use super::state::{Bridge, Handled};
use super::steps_state::Typing;
use crate::command::{Claimed, CommandAction, Outcome};
use crate::event::{CommandStep, EndCause, EventKind, Source};
use crate::id::{CommandId, ExecutionId, SessionId};
use crate::port::StoreError;
use crate::screen::ScreenState;

const MASTER_STEER_TAG: &str = "master:steer";
const MAX_STEER_DRAFT_CLEARS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitHistory {
    Fresh,
    Waited,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Normal,
    ContinueNudge,
    MasterSteer,
}

#[derive(Clone, Copy)]
struct InputMode {
    history: WaitHistory,
    kind: InputKind,
}

fn is_master_steer(claimed: &Claimed, tags: &[String]) -> bool {
    claimed.principal == "human" && tags.iter().any(|tag| tag == MASTER_STEER_TAG)
}

impl Bridge {
    pub(super) fn input(
        &mut self,
        claimed: &Claimed,
        text: &str,
        tags: &[String],
    ) -> Result<Handled, StoreError> {
        const RECOVERY_COOLDOWN_MS: i64 = 120_000;
        let finished = |outcome| Ok(Handled::Finished(outcome));
        let waited = self
            .sessions
            .get(&claimed.session_id)
            .and_then(|view| view.inputs.waiting.get(&claimed.command_id).cloned());
        let Some(active) = self.running(&claimed.session_id) else {
            if let Some(waited_on) = waited {
                return finished(Outcome::Failed(
                    self.ended_untyped(&claimed.session_id, waited_on.as_ref()),
                ));
            }
            return finished(Outcome::Failed(format!(
                "{} runs no execution",
                claimed.session_id
            )));
        };
        if let Some(Some(waited_on)) = &waited
            && *waited_on != active.execution_id
        {
            return finished(Outcome::Failed(
                self.ended_untyped(&claimed.session_id, Some(waited_on)),
            ));
        }
        match self.typing_of(claimed, &active.execution_id) {
            Typing::Due => {}
            Typing::Done => return finished(Outcome::Succeeded),
            Typing::Unknown => {
                return finished(Outcome::Failed(format!("the text {MAY_HAVE_TYPED}")));
            }
        }
        let continue_nudge =
            text.trim().eq_ignore_ascii_case("continue") && claimed.principal != "human";
        if continue_nudge {
            if self
                .sessions
                .get(&claimed.session_id)
                .and_then(|v| v.last_progress_at_ms)
                .is_some_and(|at| claimed.created_at_ms > 0 && at > claimed.created_at_ms)
            {
                return finished(Outcome::Cancelled(
                    "superseded by worker progress".to_string(),
                ));
            }
            if claimed.principal == "spawn_supervisor"
                && self
                    .liveness_recoveries
                    .get(&claimed.session_id)
                    .is_some_and(|at| self.clock.now().0.saturating_sub(*at) < RECOVERY_COOLDOWN_MS)
            {
                return finished(Outcome::Cancelled(
                    "suppressed during liveness recovery cooldown".to_string(),
                ));
            }
        }
        let shown = active
            .follow
            .screen
            .map_or(ScreenState::Unknown, |(state, _)| state);
        let held = self.sessions.get(&claimed.session_id).and_then(|view| {
            if let Some(earlier) = view.inputs.waiting.range(..claimed.command_id).next() {
                return Some(format!("{}, sent before it, waits for its turn", earlier.0));
            }
            (!view.answered(&active.execution_id))
                .then(|| "the input typed last has not been answered yet".to_string())
        });
        if let Some(why) = held {
            return self.not_yet(claimed, &active, shown, Some(&why), continue_nudge);
        }
        let kind = if continue_nudge {
            InputKind::ContinueNudge
        } else if is_master_steer(claimed, tags) {
            InputKind::MasterSteer
        } else {
            InputKind::Normal
        };
        let history = if waited.is_some() {
            WaitHistory::Waited
        } else {
            WaitHistory::Fresh
        };
        self.type_when_ready(
            claimed,
            &active,
            text,
            shown,
            InputMode { history, kind },
        )
    }

    fn type_when_ready(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        text: &str,
        shown: ScreenState,
        mode: InputMode,
    ) -> Result<Handled, StoreError> {
        let continue_nudge = mode.kind == InputKind::ContinueNudge;
        let master_steer = mode.kind == InputKind::MasterSteer;
        let finished = |outcome| Ok(Handled::Finished(outcome));
        let mut attempt = 0;
        let mut draft_clears = 0;
        loop {
            if attempt > 0 {
                sleep(self.config.ready_interval);
            }
            attempt += 1;
            let last = attempt >= self.config.input_attempts;
            let pane = match self.capture_screen(active) {
                Ok(captured) => captured.pane,
                Err(error) => {
                    if self.terminal_gone(active) {
                        if waits(&claimed.principal) {
                            return self.not_yet(claimed, active, shown, None, continue_nudge);
                        }
                        return finished(Outcome::Failed(format!("terminal disappeared: {error}")));
                    }
                    if last {
                        return self.not_yet(
                            claimed,
                            active,
                            ScreenState::Unknown,
                            Some(&format!("pane unread ({error})")),
                            continue_nudge,
                        );
                    }
                    continue;
                }
            };
            let reading = active.driver.read_screen(&pane);
            if reading.state.accepts_input() || mode.history == WaitHistory::Fresh {
                self.append(
                    &claimed.agent_id,
                    &claimed.session_id,
                    Some(&active.execution_id),
                    Source::Bridge,
                    None,
                    EventKind::ScreenObserved {
                        state: reading.state,
                        evidence: reading.evidence,
                    },
                )?;
            }
            if master_steer
                && reading.state == ScreenState::Drafted
                && draft_clears < MAX_STEER_DRAFT_CLEARS
                && !last
            {
                draft_clears += 1;
                if let Some(handled) =
                    self.try_clear_steer_draft(claimed, active, reading.state, shown)?
                {
                    return Ok(handled);
                }
                continue;
            }
            if !reading.state.accepts_input() {
                return self.not_yet(claimed, active, reading.state, None, continue_nudge);
            }
            if let Some(hook) = &self.start_hook
                && let Err(why) =
                    hook.before_input(claimed, std::path::Path::new(active.workspace.path()))
            {
                return finished(Outcome::Failed(why));
            }
            match self.type_once(claimed, active, text)? {
                Ok(()) => return finished(Outcome::Succeeded),
                Err(Untyped::Refused(error)) => {
                    if self.terminal_gone(active) {
                        if waits(&claimed.principal) {
                            return self.not_yet(claimed, active, shown, None, continue_nudge);
                        }
                        return finished(Outcome::Failed(format!("terminal disappeared: {error}")));
                    }
                    if last {
                        return self.not_yet(
                            claimed,
                            active,
                            reading.state,
                            Some(&format!("submit text refused before typing ({error})")),
                            continue_nudge,
                        );
                    }
                }
                Err(Untyped::Unknown(error)) => {
                    return finished(Outcome::Failed(format!(
                        "submit text: {error}; the text {MAY_HAVE_TYPED}"
                    )));
                }
            }
        }
    }

    fn try_clear_steer_draft(
        &self,
        claimed: &Claimed,
        active: &Active,
        state: ScreenState,
        shown: ScreenState,
    ) -> Result<Option<Handled>, StoreError> {
        let Err(error) = self.clear_draft(active) else {
            return Ok(None);
        };
        if self.terminal_gone(active) {
            if waits(&claimed.principal) {
                return self
                    .not_yet(claimed, active, shown, None, false)
                    .map(Some);
            }
            return Ok(Some(Handled::Finished(Outcome::Failed(format!(
                "terminal disappeared: {error}"
            )))));
        }
        self.not_yet(
            claimed,
            active,
            state,
            Some(&format!("clear draft failed ({error})")),
            false,
        )
        .map(Some)
    }

    fn not_yet(
        &self,
        claimed: &Claimed,
        active: &Active,
        state: ScreenState,
        why: Option<&str>,
        continue_nudge: bool,
    ) -> Result<Handled, StoreError> {
        if !waits(&claimed.principal) {
            let why = why.map_or_else(String::new, |why| format!(": {why}"));
            return Ok(Handled::Finished(Outcome::Failed(format!(
                "pane state {state:?} {PANE_NOT_READY}{why}"
            ))));
        }
        if continue_nudge
            && self.sessions.get(&claimed.session_id).is_some_and(|view| {
                view.inputs
                    .waiting
                    .keys()
                    .any(|id| *id < claimed.command_id)
            })
        {
            return Ok(Handled::Finished(Outcome::Cancelled(
                "coalesced duplicate busy nudge".to_string(),
            )));
        }
        let unix_epoch_ms_floor: i64 = 1_000_000_000_000;
        let ttl_ms = i64::try_from(self.config.input_wait_ttl.as_millis()).unwrap_or(i64::MAX);
        let now_ms = self.clock.now().0;
        let same_clock_epoch =
            (now_ms >= unix_epoch_ms_floor) == (claimed.created_at_ms >= unix_epoch_ms_floor);
        if claimed.attempt >= self.config.input_wait_max_attempts
            || (claimed.created_at_ms > 0
                && same_clock_epoch
                && now_ms.saturating_sub(claimed.created_at_ms) >= ttl_ms)
        {
            let outcome = if continue_nudge {
                Outcome::Cancelled("waiting nudge expired before pane became ready".to_string())
            } else {
                Outcome::Failed(format!(
                    "waiting input expired before pane became ready (attempt {}, state {state:?})",
                    claimed.attempt
                ))
            };
            return Ok(Handled::Finished(outcome));
        }
        self.step(
            claimed,
            Some(&active.execution_id),
            CommandStep::Waiting,
            None,
        )?;
        Ok(Handled::Waiting {
            retry: self.config.input_wait_backoff(claimed.attempt),
        })
    }

    fn ended_untyped(&self, session: &SessionId, execution: Option<&ExecutionId>) -> String {
        let cause = execution.and_then(|execution| {
            self.sessions
                .get(session)
                .and_then(|view| view.inputs.ended.get(execution).copied())
        });
        untyped_because(cause)
    }

    pub(super) fn fail_waiting(
        &mut self,
        session: &SessionId,
        cause: Option<EndCause>,
    ) -> Result<(), StoreError> {
        let mine: Vec<CommandId> = self
            .held
            .iter()
            .filter(|(_, claimed)| &claimed.session_id == session)
            .filter(|(_, claimed)| matches!(claimed.action(), Ok(CommandAction::Input { .. })))
            .map(|(id, _)| *id)
            .collect();
        for id in mine {
            let Some(claimed) = self.held.remove(&id) else {
                continue;
            };
            match self
                .queue
                .finish(&claimed, &Outcome::Failed(untyped_because(cause)))
            {
                Ok(()) | Err(StoreError::LeaseLost { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
