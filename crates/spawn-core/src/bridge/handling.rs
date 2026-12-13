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
            // The parse error names what is wrong (a key outside the set
            // names the key).
            Err(error) => {
                return Ok(Handled::Finished(Outcome::Failed(format!(
                    "stored action is not valid: {error}"
                ))));
            }
        };
        // What a command appends comes after the session's waiting commit
        // records. While the log refuses them the command is not handled
        // (the error ends the tick; the lease brings the command back).
        self.record_unrecorded_commit(&claimed.session_id)?;
        // An end whose kill still waits off the loop (Self::kill): every
        // command but a stop or a discard waits for it, claimed again after
        // `input_wait_retry`, and meets the session as the end leaves it:
        // an input is never typed into a terminal being killed (it fails
        // once the end is done, as every waiting input does), and a start or
        // a resume goes on once nothing runs.
        if !matches!(action, CommandAction::Stop {} | CommandAction::Discard {})
            && self
                .running(&claimed.session_id)
                .is_some_and(|active| active.follow.killing.is_some())
        {
            return Ok(Handled::Waiting {
                retry: self.config.input_wait_retry,
            });
        }
        // An execution the log holds open that nothing runs any more is
        // ended first, so the command meets the session as it is.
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
            // A start or resume goes on, on a session that runs nothing.
            (_, Some(Settled::Ended(what))) => report.warnings.push(what),
        }
        match action {
            CommandAction::Start {
                engine,
                prompt,
                parent_session_id,
                from,
                model,
                // The control layer's record of the charter it gave: nothing
                // the Bridge does depends on it.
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
            CommandAction::Input { text, .. } => self.input(claimed, &text),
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

    /// The session's open execution: the Bridge's view's, or, when that
    /// runs none, the log's ([`EventLog::open_execution`](crate::port::EventLog::open_execution)), taken back into
    /// the view as its `execution.started` has it, with a warning. The view
    /// follows the log, but one that missed a record would otherwise answer
    /// "runs no execution" while the log refuses every start until an end
    /// that nothing would write. Taking the record back adopts no engine:
    /// what runs it is checked next ([`Self::settle`], the stop's end).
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

    /// The open execution the log answered with (`record`, an
    /// `execution.started`), put into the session's view as the fold would
    /// have: the view follows the log again.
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

    /// Before a start, a resume or an input acts on its session: the
    /// session's open execution (the log's, which the Bridge's view
    /// follows) is checked against what runs. One that no runner of the
    /// Bridge's own runs any more (its terminal gone, or there and hosting
    /// no runner: a dead pane, a shell restored after a restart) is ended
    /// now, through the end every execution takes (final checkpoint,
    /// terminal killed, unmount, `execution.ended`), as `exited` when its
    /// runner left an exit status and as `lost` with what the host saw
    /// otherwise. Without this the command would fail on an execution that
    /// will never answer: a start or resume refused because the session
    /// "already runs" one, an input refused at a pane that hosts no engine,
    /// until a later tick ended it, or forever while the terminal stays.
    ///
    /// Nothing to settle (`None`): no open execution, a running one, an end
    /// already under way (the normal path finishes it), the command's own
    /// execution (a retried start goes on from it), or a host that cannot
    /// tell. The engine in an untracked terminal is never adopted: it is
    /// ended, and the terminal killed.
    pub(super) fn settle(
        &mut self,
        claimed: &Claimed,
        tick: &mut TickReport,
    ) -> Result<Option<Settled>, StoreError> {
        let Some(mut active) = self.open(claimed, tick)? else {
            return Ok(None);
        };
        if active.execution_id == ExecutionId::for_command(claimed.command_id)
            || active.reported_end.is_some()
            || active.unmounting
        {
            return Ok(None);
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
            // The command being handled is finished by the tick, with its
            // own outcome; every other input waiting on the execution fails.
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
        // Its end stays due: each tick tries it again, as a stop's.
        let pending = active.follow.killing.is_some();
        if let Some(held) = self
            .sessions
            .get_mut(&claimed.session_id)
            .and_then(|view| view.active.as_mut())
        {
            held.reported_end = active.reported_end;
            held.follow.end_failures = active.follow.end_failures;
            held.follow.end_tried_at = active.follow.end_tried_at;
            held.follow.kill_failed_at = active.follow.kill_failed_at;
            held.follow.end_error.clone_from(&active.follow.end_error);
            held.follow.killing.clone_from(&active.follow.killing);
            held.follow.evidence = active.follow.evidence;
        }
        if pending {
            // Its kill still waits for the engine's processes: no failure.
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
