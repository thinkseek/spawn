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

impl Bridge {
    /// An input typed into the running engine, at most once ([`Self::type_once`]),
    /// on a ready pane, after every earlier input of the session that waits,
    /// and only once the input typed last was answered
    /// ([`SessionView::answered`](super::view::SessionView::answered)). When it cannot be typed yet, an input of
    /// Spawn's own loops is refused at once ([`PANE_NOT_READY`]: they retry
    /// on their own schedule) and any other waits for its turn
    /// ([`Self::not_yet`]).
    pub(super) fn input(&mut self, claimed: &Claimed, text: &str) -> Result<Handled, StoreError> {
        const RECOVERY_COOLDOWN_MS: i64 = 120_000;
        let finished = |outcome| Ok(Handled::Finished(outcome));
        let waited = self
            .sessions
            .get(&claimed.session_id)
            .and_then(|view| view.inputs.waiting.get(&claimed.command_id).cloned());
        let Some(active) = self.running(&claimed.session_id) else {
            // One that waited outlived its execution: it is never typed.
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
        // Nor in a later execution: a resume does not revive it.
        if let Some(Some(waited_on)) = &waited
            && *waited_on != active.execution_id
        {
            return finished(Outcome::Failed(
                self.ended_untyped(&claimed.session_id, Some(waited_on)),
            ));
        }
        // A retried input is never typed twice.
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
        // Behind an earlier input that waits, or a typing not answered yet.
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
        self.type_when_ready(
            claimed,
            &active,
            text,
            waited.is_some(),
            shown,
            continue_nudge,
        )
    }

    /// Read the pane and type `text` if it is ready, else leave the input to
    /// [`Self::not_yet`]. `waited`: the input was recorded waiting before.
    fn type_when_ready(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        text: &str,
        waited: bool,
        shown: ScreenState,
        continue_nudge: bool,
    ) -> Result<Handled, StoreError> {
        let finished = |outcome| Ok(Handled::Finished(outcome));
        // A failed capture or a staging refused, on a terminal still there,
        // spends one attempt; out of attempts, the input is not ready, which
        // typed nothing. Only a terminal that is gone fails one that cannot
        // wait; one that waits is failed by the execution's end, with why.
        let mut attempt = 0;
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
            // A waiting input's busy readings are not recorded again each
            // time it is tried: they are no new fact.
            if reading.state.accepts_input() || !waited {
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
            if !reading.state.accepts_input() {
                return self.not_yet(claimed, active, reading.state, None, continue_nudge);
            }
            // The host's preparation of the workspace (a contracted
            // delivery's context, checked against the contract now) comes
            // right before the text is typed; a refusal types nothing.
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

    /// An input that cannot be typed yet (the pane shows `state`, or `why`):
    /// one of Spawn's own loops is refused at once, `pane state <state> does
    /// not accept input`, having typed nothing; duplicate non-human `continue`
    /// nudges coalesce and aged waits expire cleanly; otherwise recorded as
    /// waiting (`command.step` `waiting`) with bounded exponential backoff.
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

    /// Why an input that waited on `execution` was never typed: the
    /// session was stopped, or its execution ended otherwise, first.
    fn ended_untyped(&self, session: &SessionId, execution: Option<&ExecutionId>) -> String {
        let cause = execution.and_then(|execution| {
            self.sessions
                .get(session)
                .and_then(|view| view.inputs.ended.get(execution).copied())
        });
        untyped_because(cause)
    }

    /// Fail every input of `session` this Bridge left waiting, now that its
    /// execution has ended (`cause`): none of them was typed. One claimed by
    /// someone else since is failed when it is claimed next. A command of
    /// another kind left waiting for the end's kill (a stop, a start or a
    /// resume: [`Settled::Pending`](super::state::Settled::Pending)) is not failed: claimed again, it meets
    /// the session as the end left it (a stop then succeeds).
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
