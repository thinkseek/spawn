//! Pressing a key and typing once, at most once.

use super::active::Active;
use super::input_rules::{GONE_DIALOG, RESOLVE_PRINCIPAL, Untyped};
use super::prompt_state::DueAnswer;
use super::state::Bridge;
use super::steps_state::Press;
use crate::command::{Claimed, NamedKey, Outcome};
use crate::event::{CommandStep, EventKind, Source};
use crate::port::StoreError;
use crate::screen::ScreenState;
use crate::tui::{KeyChord, KeyChordSequence};

impl Bridge {
    /// A key command: its key pressed in the running engine's pane, at
    /// once and in any pane state, at most once. Unlike an input it never
    /// waits: Esc interrupts a busy turn, and the arrows, Enter, Y and N
    /// answer a dialog, the very states in which text waits. So it may
    /// overtake an input sent before it that still waits. Handling is
    /// serial, and an input's typing (stage, paste, Enter) is one call
    /// ([`Self::type_once`]), so a key lands before or after it, never
    /// between its paste and its Enter. The intent is recorded before the
    /// key goes (`pressing`) and the send after (`pressed`): a retried key
    /// whose `pressing` has no `pressed` is not sent again.
    pub(super) fn press(
        &mut self,
        claimed: &Claimed,
        key: NamedKey,
    ) -> Result<Outcome, StoreError> {
        // Pressed already (the Bridge's audited startup answer, or a press
        // before a restart): done, whatever runs now.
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

    /// Whether a resolver's key may still go (design section 8, PR 3
    /// pitfall 2: a person and the resolver may both answer one dialog):
    /// the pane, read now, still shows a dialog to the engine's driver
    /// (`Permission`, or its startup trust dialog), and no other command of
    /// the session was recorded `pressed` or `typed` since this one was
    /// accepted. A pane that cannot be read is no dialog.
    ///
    /// Returns [`DueAnswer::Due`] carrying `Some(guard)` for selection-observable
    /// `StyledVt` snapshots (or `None` on plain fallback), or [`DueAnswer::Gone`].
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
            // Not seen accepted: whether anything went since cannot be told.
            (None, _) => true,
        };
        if shows && !moved {
            DueAnswer::Due(captured.expected_guard())
        } else {
            DueAnswer::Gone
        }
    }

    /// Text into the engine's input box, at most once, ending with the
    /// command's marker ([`crate::message`], recorded `message.typed`): the
    /// text is staged first (no key goes), the intent recorded before the keys go and the
    /// completion after, so a retried command or a restarted Bridge can tell
    /// whether it was typed. A staging refused is [`Untyped::Refused`] with
    /// nothing recorded: nothing was typed, and that is what the log says.
    /// What the workspace store has to tell and no prompt carried yet goes
    /// before it, and is marked told in the store once the typing is recorded.
    pub(super) fn type_once(
        &self,
        claimed: &Claimed,
        active: &Active,
        text: &str,
    ) -> Result<Result<(), Untyped>, StoreError> {
        // What the workspace store has to tell the agent goes first. It is
        // the store's record, not this process's memory, so a restart
        // between the checkpoint and this prompt loses none of it.
        let notices = self.workspaces.notices(&active.workspace);
        let text = if notices.is_empty() {
            text.to_string()
        } else {
            format!("{}\n\n{text}", notices.join("\n\n"))
        };
        // The message's id, at the end of the whole text: the transcript
        // line that holds it is the message taken ([`crate::message`]). On
        // the line of a one-line text, whatever the pane reads: in a pane
        // that reads lines, a marker on a line of its own would make one
        // input four submissions at the paste (the text, a blank line, the
        // marker, the answer line), and an engine that acts on the first
        // line could exit
        // before the Enter that follows the paste (003, rev-e's
        // analysis-003-flake.md).
        let one_line = !text.contains('\n');
        let text = crate::message::marked(&text, claimed.command_id, one_line);
        let typed = {
            // A merge of main into the workspace waits while this types,
            // and once it gets the workspace it finds the `typed` step
            // recorded: no merge writes the workspace under the turn this
            // starts ([`WorkspaceStore::merge_base_when`]).
            let _held = self.workspaces.hold(&active.workspace);
            if let Err(error) =
                self.terminals
                    .stage_text(&active.terminal(), &active.workspace, &text)
            {
                return Ok(Err(Untyped::Refused(error)));
            }
            // The text about to be typed carries the marker: the record that
            // tells this command's message from one an older Spawn typed
            // without it, which no `message.taken` can ever name.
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
        // After the hold: telling the store takes the branch's lock too.
        if typed.is_ok() && !notices.is_empty() {
            self.workspaces.notices_told(&active.workspace, &notices);
        }
        Ok(typed.map_err(Untyped::Unknown))
    }

    /// Whether `has-session` says the terminal is gone. A host call that
    /// failed on a terminal that is still there, or that cannot be told
    /// (the check failed too), is a transient failure, not a lost terminal.
    pub(super) fn terminal_gone(&self, active: &Active) -> bool {
        matches!(
            self.terminals
                .is_alive(&active.terminal(), &active.workspace),
            Ok(false)
        )
    }
}
