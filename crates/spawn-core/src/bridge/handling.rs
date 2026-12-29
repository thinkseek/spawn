//! Handling a claimed command and settling it.

use super::active::{Active, Begin};
use super::input_rules::cause_name;
use super::report::TickReport;
use super::state::{Bridge, Handled, Settled};
use crate::command::{Claimed, CommandAction, Outcome};
use crate::driver::driver_or_default;
use crate::event::{EventKind, EventRecord, Source};
use crate::id::{ExecutionId, SessionId, WorkspaceId};
use crate::port::StoreError;

impl Bridge {
    pub(super) fn handle(
        &mut self,
        claimed: &Claimed,
        report: &mut TickReport,
    ) -> Result<Handled, StoreError> {
        let action = match claimed.action() {
            Ok(action) => action,
            Err(error) => {
                return Ok(Handled::Finished(Outcome::Failed(format!(
                    "stored action is not valid: {error}"
                ))));
            }
        };
        self.record_unrecorded_commit(&claimed.session_id)?;
        if !matches!(action, CommandAction::Stop {} | CommandAction::Discard {})
            && self
                .running(&claimed.session_id)
                .is_some_and(|active| active.follow.killing.is_some())
        {
            return Ok(Handled::Waiting {
                retry: self.config.input_wait_retry,
            });
        }
        let settled = match &action {
            CommandAction::Start { .. }
            | CommandAction::Resume { .. }
            | CommandAction::Input { .. }
            | CommandAction::Key { .. } => self.settle(claimed, report)?,
            CommandAction::Stop {} | CommandAction::Discard {} => None,
        };
        match (&action, settled) {
            (_, None) => {}
            (_, Some(Settled::Pending)) => {
                return Ok(Handled::Waiting {
                    retry: self.config.input_wait_retry,
                });
            }
            (_, Some(Settled::Ending(why))) => {
                return Ok(Handled::Finished(Outcome::Failed(why)));
            }
            (CommandAction::Input { .. }, Some(Settled::Ended(what))) => {
                return Ok(Handled::Finished(Outcome::Failed(format!(
                    "{what}; an input needs a running engine: resume the session"
                ))));
            }
            (CommandAction::Key { .. }, Some(Settled::Ended(what))) => {
                return Ok(Handled::Finished(Outcome::Failed(format!(
                    "{what}; a key needs a running engine: resume the session"
                ))));
            }
            (_, Some(Settled::Ended(what))) => report.warnings.push(what),
        }
        match action {
            CommandAction::Start {
                engine,
                prompt,
                parent_session_id,
                from,
                model,
                charter: _,
                model_label,
            } => self.start(
                claimed,
                &Begin {
                    prompt: &prompt,
                    parent: parent_session_id.as_ref(),
                    native: None,
                    from: from.as_deref(),
                    model,
                    model_label: model_label.as_deref(),
                    driver: driver_or_default(&engine),
                },
                report,
            ),
            CommandAction::Input { text, tags } => self.input(claimed, &text, &tags),
            CommandAction::Key { key } => self.press(claimed, key).map(Handled::Finished),
            CommandAction::Stop {} => self.stop(claimed, false, report),
            CommandAction::Discard {} => self.stop(claimed, true, report),
            CommandAction::Resume { prompt, model } => {
                self.resume(claimed, prompt.as_deref(), model, report)
            }
        }
    }

    pub(super) fn running(&self, session: &SessionId) -> Option<Active> {
        self.sessions.get(session)?.active.clone()
    }

    pub(super) fn open(
        &mut self,
        claimed: &Claimed,
        report: &mut TickReport,
    ) -> Result<Option<Active>, StoreError> {
        if let Some(active) = self.running(&claimed.session_id) {
            return Ok(Some(active));
        }
        let Some(active) = self
            .log
            .open_execution(&claimed.session_id)?
            .and_then(|record| self.track_from_log(&claimed.session_id, &record))
        else {
            return Ok(None);
        };
        report.warnings.push(format!(
            "{}: the log holds execution {} open and this Bridge's view had none; it is \
             followed again",
            claimed.session_id, active.execution_id
        ));
        Ok(Some(active))
    }

    pub(super) fn track_from_log(
        &mut self,
        session: &SessionId,
        record: &EventRecord,
    ) -> Option<Active> {
        let EventKind::ExecutionStarted { workspace, .. } = &record.event.kind else {
            return None;
        };
        let active = Active::started(record, self.workspaces.canonical(workspace))?;
        if let Some(view) = self.sessions.get_mut(session) {
            view.active = Some(active.clone());
        }
        Some(active)
    }

    pub(super) fn settle(
        &mut self,
        claimed: &Claimed,
        tick: &mut TickReport,
    ) -> Result<Option<Settled>, StoreError> {
        let Some(mut active) = self.open(claimed, tick)? else {
            return Ok(None);
        };
        if active.execution_id == ExecutionId::for_command(claimed.command_id) {
            return Ok(None);
        }
        if active.reported_end.is_some() || active.unmounting {
            return Ok(Some(Settled::Ending(format!(
                "{}'s execution {} is ending \
                 ({}); input and keys cannot reach it",
                claimed.session_id,
                active.execution_id,
                if active.unmounting {
                    "unmounting"
                } else {
                    "reported end"
                }
            ))));
        }
        let mut report = TickReport::default();
        let Ok(Some((cause, exit_code, signal))) =
            self.not_running(&claimed.session_id, &mut active, &mut report)
        else {
            return Ok(None);
        };
        let seen = active
            .follow
            .evidence
            .clone()
            .unwrap_or_else(|| format!("its runner exited ({exit_code:?})"));
        if let Some(evidence) = active.follow.evidence.take() {
            active.follow.evidence = Some(format!("{evidence}; found by {}", claimed.command_id));
        }
        let ended = self.end(
            &claimed.agent_id,
            &claimed.session_id,
            &mut active,
            (cause, exit_code, signal),
            false,
            &mut report,
        )?;
        self.catch_up()?;
        tick.notes.append(&mut report.notes);
        if ended {
            self.held.remove(&claimed.command_id);
            self.fail_waiting(&claimed.session_id, Some(cause))?;
            tick.warnings.append(&mut report.warnings);
            return Ok(Some(Settled::Ended(format!(
                "{}'s execution {} was not running ({seen}); it ended as {}",
                claimed.session_id,
                active.execution_id,
                cause_name(cause)
            ))));
        }
        let pending = active.follow.killing.is_some();
        self.sync_held_end(&claimed.session_id, &mut active);
        if pending {
            tick.warnings.append(&mut report.warnings);
            return Ok(Some(Settled::Pending));
        }
        report.warnings.insert(
            0,
            format!(
                "{}'s execution {} is not running ({seen}) and its end is not done yet",
                claimed.session_id, active.execution_id
            ),
        );
        Ok(Some(Settled::Ending(report.warnings.join("; "))))
    }

    pub(super) fn sync_held_end(
        &mut self,
        session_id: &SessionId,
        active: &mut super::active::Active,
    ) {
        if let Some(held) = self
            .sessions
            .get_mut(session_id)
            .and_then(|view| view.active.as_mut())
        {
            held.reported_end = active.reported_end;
            held.follow.end_failures = active.follow.end_failures;
            held.follow.end_tried_at = active.follow.end_tried_at;
            held.follow.kill_failed_at = active.follow.kill_failed_at;
            held.follow.end_error.clone_from(&active.follow.end_error);
            held.follow.killing.clone_from(&active.follow.killing);
            held.follow.evidence = active.follow.evidence.take();
        }
    }

    pub(super) fn link_parent_session(
        &self,
        claimed: &Claimed,
        parent: Option<&SessionId>,
        workspace: &WorkspaceId,
    ) -> Result<(), StoreError> {
        let Some(parent_session) = parent else {
            return Ok(());
        };
        let linked = self.append(
            &claimed.agent_id,
            &claimed.session_id,
            None,
            Source::Bridge,
            Some(format!("{}:linked:{parent_session}", claimed.session_id)),
            EventKind::SessionLinked {
                parent_session_id: parent_session.clone(),
            },
        );
        if let Err(error) = linked {
            self.give_up_mount(claimed, workspace, error.to_string());
            return Err(error);
        }
        Ok(())
    }
}
