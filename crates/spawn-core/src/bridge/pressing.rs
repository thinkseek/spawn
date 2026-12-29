//! Pressing a key and typing once, at most once.

use super::active::Active;
use super::input_rules::{GONE_DIALOG, RESOLVE_PRINCIPAL, Untyped};
use super::prompt_state::DueAnswer;
use super::state::Bridge;
use super::steps_state::Press;
use crate::command::{Claimed, NamedKey, Outcome};
use crate::event::{CommandStep, EventKind, Source};
use crate::port::{KeySendError, StoreError, TerminalError};
use crate::screen::ScreenState;
use crate::tui::{KeyChord, KeyChordSequence};

impl Bridge {
    pub(super) fn press(
        &mut self,
        claimed: &Claimed,
        key: NamedKey,
    ) -> Result<Outcome, StoreError> {
        if self.recorded_steps(claimed).press == Press::Pressed {
            return Ok(Outcome::Succeeded);
        }
        let Some(active) = self.running(&claimed.session_id) else {
            return Ok(Outcome::Failed(format!(
                "{} runs no execution: a key needs a running engine; resume the session",
                claimed.session_id
            )));
        };
        let expected_guard = if claimed.principal == RESOLVE_PRINCIPAL
            && self.recorded_steps(claimed).press == Press::Due
        {
            match self.answer_still_due(claimed, &active) {
                DueAnswer::Due(guard) => guard,
                DueAnswer::Gone => return Ok(Outcome::Failed(GONE_DIALOG.to_string())),
            }
        } else {
            None
        };
        match self.recorded_steps(claimed).press {
            Press::Due => {}
            Press::Pressed => return Ok(Outcome::Succeeded),
            Press::Pressing => {
                return Ok(Outcome::Failed(format!(
                    "the key {} may have reached the pane before the Bridge stopped; it is \
                     not sent again",
                    key.name()
                )));
            }
            Press::Aborted => {
                return Ok(Outcome::Failed(format!(
                    "the key {} aborted before sending (dialog guard drifted); it is \
                     not sent again",
                    key.name()
                )));
            }
        }
        self.step(
            claimed,
            Some(&active.execution_id),
            CommandStep::Pressing,
            None,
        )?;
        let chords = KeyChordSequence::single(KeyChord::from(key));
        match self.terminals.send_key_chords(
            &active.terminal(),
            &active.workspace,
            &chords,
            expected_guard,
        ) {
            Ok(()) => {
                self.step(
                    claimed,
                    Some(&active.execution_id),
                    CommandStep::Pressed,
                    None,
                )?;
                Ok(Outcome::Succeeded)
            }
            Err(error) => {
                if error.is_guard_retryable() {
                    self.step(
                        claimed,
                        Some(&active.execution_id),
                        CommandStep::PressAborted,
                        None,
                    )?;
                }
                let gone = if self.terminal_gone(&active) {
                    "; the terminal is gone"
                } else {
                    ""
                };
                Ok(Outcome::Failed(format!(
                    "press {}: {error}{gone}",
                    key.name()
                )))
            }
        }
    }

    fn answer_still_due(&self, claimed: &Claimed, active: &Active) -> DueAnswer {
        let Ok(captured) = self.capture_screen(active) else {
            return DueAnswer::Gone;
        };
        let pane = &captured.pane;
        let shows = active.driver.read_screen(pane).state == ScreenState::Permission
            || active.driver.startup_answer(pane).is_some();
        let view = self.sessions.get(&claimed.session_id);
        let accepted = view.and_then(|view| view.accepted_at.get(&claimed.command_id));
        let moved = match (accepted, view.and_then(|view| view.last_effect)) {
            (Some(accepted), Some(effect)) => effect > *accepted,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if shows && !moved {
            DueAnswer::Due(captured.expected_guard())
        } else {
            DueAnswer::Gone
        }
    }

    pub(super) fn type_once(
        &self,
        claimed: &Claimed,
        active: &Active,
        text: &str,
    ) -> Result<Result<(), Untyped>, StoreError> {
        let notices = self.workspaces.notices(&active.workspace);
        let text = if notices.is_empty() {
            text.to_string()
        } else {
            format!("{}\n\n{text}", notices.join("\n\n"))
        };
        let one_line = !text.contains('\n');
        let text = crate::message::marked(&text, claimed.command_id, one_line);
        let typed = {
            let _held = self.workspaces.hold(&active.workspace);
            if let Err(error) =
                self.terminals
                    .stage_text(&active.terminal(), &active.workspace, &text)
            {
                return Ok(Err(Untyped::Refused(error)));
            }
            self.append(
                &claimed.agent_id,
                &claimed.session_id,
                Some(&active.execution_id),
                Source::Bridge,
                Some(format!("{}:message", claimed.command_id)),
                EventKind::MessageTyped {
                    command_id: claimed.command_id,
                },
            )?;
            self.step(
                claimed,
                Some(&active.execution_id),
                CommandStep::Typing,
                None,
            )?;
            let typed = self
                .terminals
                .submit_staged(&active.terminal(), &active.workspace);
            if typed.is_ok() {
                self.step(
                    claimed,
                    Some(&active.execution_id),
                    CommandStep::Typed,
                    None,
                )?;
            }
            typed
        };
        if typed.is_ok() && !notices.is_empty() {
            self.workspaces.notices_told(&active.workspace, &notices);
        }
        Ok(typed.map_err(Untyped::Unknown))
    }

    pub(super) fn clear_draft(&self, active: &Active) -> Result<(), KeySendError> {
        let chord = KeyChord::parse("ctrl+u").map_err(TerminalError)?;
        let chords = KeyChordSequence::single(chord);
        self.terminals
            .send_key_chords(&active.terminal(), &active.workspace, &chords, None)
    }

    pub(super) fn terminal_gone(&self, active: &Active) -> bool {
        matches!(
            self.terminals
                .is_alive(&active.terminal(), &active.workspace),
            Ok(false)
        )
    }
}
