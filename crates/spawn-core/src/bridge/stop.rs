//! Stopping and resuming a session.

use super::active::Begin;
use super::config::END_RETRY_MS;
use super::report::TickReport;
use super::state::{Bridge, Handled};
use crate::command::{Claimed, Outcome};
use crate::driver::driver_or_default;
use crate::event::{EndCause, ModelProfile};
use crate::id::ExecutionId;
use crate::port::{Runner, StoreError};

impl Bridge {
    /// `Stop`, or with `discard` the `Discard` that unmounts even when the
    /// final checkpoint fails.
    pub(super) fn stop(
        &mut self,
        claimed: &Claimed,
        discard: bool,
        tick: &mut TickReport,
    ) -> Result<Handled, StoreError> {
        // No execution open in the log: no end to wait for. One the log
        // holds open is ended here even when this Bridge's view had lost it.
        // So a stop that waited for its kill succeeds here once its end is
        // done.
        let Some(mut active) = self.open(claimed, tick)? else {
            return Ok(Handled::Finished(Outcome::Succeeded));
        };
        let mut report = TickReport::default();
        // A stop of an end already under way keeps its cause.
        let (cause, exit_code, signal) =
            active
                .reported_end
                .unwrap_or((EndCause::Stopped, None, None));
        // A stop that finds no runner of its own there (the terminal gone,
        // or hosting no runner) still writes the end the log waits for, and
        // says what it found.
        if active.reported_end.is_none() && !active.unmounting && active.follow.evidence.is_none() {
            let seen = match self.terminals.runner(&active.terminal(), &active.workspace) {
                Ok(Runner::Gone) => Some(format!("its terminal {} is gone", active.terminal())),
                Ok(Runner::Untracked(seen)) => Some(seen),
                Ok(Runner::Running) | Err(_) => None,
            };
            active.follow.evidence = seen.map(|seen| {
                format!(
                    "{seen}: no runner was running when {} came",
                    claimed.command_id
                )
            });
        }
        let ended = self.end(
            &claimed.agent_id,
            &claimed.session_id,
            &mut active,
            (cause, exit_code, signal),
            discard,
            &mut report,
        )?;
        self.catch_up()?;
        tick.notes.append(&mut report.notes);
        if ended {
            // What waited for a turn of this execution is never typed.
            self.fail_waiting(&claimed.session_id, Some(cause))?;
            // A discard that lost work says so in the tick's report too.
            tick.warnings.append(&mut report.warnings);
            return Ok(Handled::Finished(Outcome::Succeeded));
        }
        // The stop stays due: each tick tries the same end again.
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
        if active.follow.killing.is_some() {
            // Its kill still waits for the engine's processes, off the loop:
            // the stop waits, claimed again after `input_wait_retry`, and
            // succeeds once the end that the ticks go on with is done.
            tick.warnings.append(&mut report.warnings);
            return Ok(Handled::Waiting {
                retry: self.config.input_wait_retry,
            });
        }
        if report.warnings.is_empty() {
            // Nothing failed in this attempt: the end waits on a failure an
            // earlier one met (the kill's, read by a tick's pass over the
            // session, or the checkpoint's), and says which.
            report
                .warnings
                .push(if active.follow.kill_failed_at.is_some() {
                    format!(
                        "{}: the end waits: {}; the kill is tried again within {} s",
                        claimed.session_id,
                        active
                            .follow
                            .end_error
                            .as_deref()
                            .unwrap_or("the runner outlived its kill"),
                        END_RETRY_MS / 1000
                    )
                } else {
                    format!(
                        "{}: the end is stalled and its final checkpoint retried every {} s{}; a \
                     discard command gives the uncommitted work up",
                        claimed.session_id,
                        END_RETRY_MS / 1000,
                        active
                            .follow
                            .end_error
                            .as_deref()
                            .map(|error| format!(" ({error})"))
                            .unwrap_or_default()
                    )
                });
        }
        Ok(Handled::Finished(Outcome::Failed(
            report.warnings.join("; "),
        )))
    }

    pub(super) fn resume(
        &mut self,
        claimed: &Claimed,
        prompt: Option<&str>,
        model: Option<ModelProfile>,
        report: &mut TickReport,
    ) -> Result<Handled, StoreError> {
        // A retried resume whose execution started goes on in `start`.
        let ours = ExecutionId::for_command(claimed.command_id);
        if self
            .running(&claimed.session_id)
            .is_some_and(|active| active.execution_id != ours)
        {
            return Ok(Handled::Finished(Outcome::Failed(format!(
                "{} still runs an execution",
                claimed.session_id
            ))));
        }
        let Some((native, engine, label)) =
            self.sessions.get(&claimed.session_id).and_then(|view| {
                view.native
                    .clone()
                    .map(|native| (native, view.engine.clone(), view.model_label.clone()))
            })
        else {
            return Ok(Handled::Finished(Outcome::Failed(
                "no native session to resume".to_string(),
            )));
        };
        self.start(
            claimed,
            &Begin {
                prompt: prompt.unwrap_or(""),
                parent: None,
                native: Some(native.as_str()),
                from: None,
                model,
                // A resume runs the model label its session last started on
                // (its `execution.started`), the host's only when that
                // recorded none.
                model_label: label.as_deref(),
                driver: driver_or_default(&engine),
            },
            report,
        )
    }
}
