//! Ending an execution: the final checkpoint, a gone runner, and the end
//! recorded.

use super::active::{Active, Ending};
use super::config::{END_ATTEMPTS, END_RETRY_MS};
use super::report::TickReport;
use super::state::Bridge;
use crate::event::{CheckpointReason, EventKind, Source};
use crate::id::{AgentId, SessionId};
use crate::port::{Runner, StoreError};

impl Bridge {
    /// Kill, final checkpoint, unmount, then `execution.ended`. Returns
    /// false when the terminal's runner outlived its kill or the final
    /// checkpoint failed; the execution then stays active, its workspace
    /// mounted, and the next tick tries the same end again. It is false too
    /// while the kill still waits off the loop for the engine's processes
    /// ([`Self::kill`]; `active.follow.killing` is then set): the end is
    /// pending, not failed, and the next attempt goes on from it.
    ///
    /// The kill comes first, and returns only once the runner and every
    /// process it started have exited ([`TerminalHost::terminate`](crate::port::TerminalHost::terminate)): an
    /// engine that is stopped writes until it is gone, and a checkpoint
    /// taken before that missed its last writes, which the unmount then
    /// deleted (028's stop, a line written after the checkpoint lost). So
    /// nothing the engine wrote can land after the final checkpoint. Every
    /// end takes this way: a stop, an exit (the engine gone, what it left
    /// running not), a lost runner and an abandoned start.
    ///
    /// A failed final checkpoint never leads to an unmount: its workspace
    /// holds the only copy of what the execution did not commit; nor does a
    /// runner that outlived its kill, which may still write there. After
    /// [`END_ATTEMPTS`] failures of either the end is stalled:
    /// `execution.end_stalled` is recorded and warned once, and the end is
    /// retried every [`END_RETRY_MS`] until it gets through. Only `discard`
    /// (a person's or the supervisor's decision) unmounts a workspace whose
    /// final checkpoint failed, and only once its runner is gone.
    pub(super) fn end(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
        ending: Ending,
        discard: bool,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        let (cause, exit_code, signal) = ending;
        active.reported_end = Some(ending);
        // The checkpoint and the terminal are behind an end that recorded
        // its unmount: what is left is the unmount and the record.
        if active.unmounting {
            if self.kill_waits(active) {
                return Ok(false);
            }
            // A restart may find the engine's terminal still there.
            let Some(killed) = self.kill(session, active, report) else {
                return Ok(false);
            };
            if let Err(error) = killed {
                active.follow.kill_failed_at = Some(self.clock.now().0);
                let error = format!("terminate {}: {error}", active.terminal());
                active.follow.end_error = Some(error.clone());
                report.warnings.push(error);
                return Ok(false);
            }
            active.follow.kill_failed_at = None;
            active.follow.end_error = None;
            return self.finish_end(agent_id, session, active, ending, report);
        }
        // A checkpoint whose record waits is recorded before the end.
        if let Err(error) = self.record_unrecorded_commit(session) {
            report.warnings.push(format!(
                "{session}: a commit record waits, its append failed: {error}; the end is \
                 tried again"
            ));
            return Ok(false);
        }
        let now = self.clock.now().0;
        let stalled = active.follow.end_failures >= END_ATTEMPTS;
        if stalled
            && !discard
            && active
                .follow
                .end_tried_at
                .is_some_and(|at| now.saturating_sub(at) < END_RETRY_MS)
        {
            return Ok(false);
        }
        // A runner that outlived its last kill: the next waits, so a runner
        // that will not die is killed (and waited for, off the loop) once
        // per END_RETRY_MS, not every tick.
        if self.kill_waits(active) {
            return Ok(false);
        }
        active.follow.end_tried_at = Some(now);
        let runner_already_gone = self.runner_is_gone(active);
        // The runner first, gone with everything it started: what the engine
        // writes as it dies is in the checkpoint below. A kill still waiting
        // for its processes leaves the end pending (no failure): the next
        // attempt reads it.
        let Some(killed) = self.kill(session, active, report) else {
            return Ok(false);
        };
        if let Err(error) = killed {
            active.follow.kill_failed_at = Some(now);
            let error = format!("terminate {}: {error}", active.terminal());
            report.warnings.push(error.clone());
            return self.end_failed(agent_id, session, active, (false, error), report);
        }
        active.follow.kill_failed_at = None;
        active.follow.end_error = None;
        if !self.skip_absent_workspace_checkpoint(session, active, runner_already_gone, report) {
            let committed = self.checkpoint(
                agent_id,
                session,
                active,
                CheckpointReason::ExecutionEnded,
                None,
                report,
            )?;
            if !committed && discard {
                report.warnings.push(format!(
                    "{session}: final checkpoint failed; discarded: unmounting {} with what it \
                     did not commit",
                    active.workspace
                ));
            } else if !committed {
                let error = report.warnings.last().cloned().unwrap_or_default();
                return self.end_failed(agent_id, session, active, (true, error), report);
            }
        }
        // The transcript is whole now, and a container's copy goes next.
        // A copy that fails is made on a later pass ([`Self::archive_ended`]).
        self.keep_archive(agent_id, session, active, false, report);
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:unmounting", active.execution_id)),
            EventKind::ExecutionUnmounting,
        )?;
        active.unmounting = true;
        self.finish_end(
            agent_id,
            session,
            active,
            (cause, exit_code, signal),
            report,
        )
    }

    /// Whether `active`'s runner is already reported gone.
    fn runner_is_gone(&self, active: &Active) -> bool {
        match self.runners.as_ref() {
            Some(runners) => matches!(runners.get(&active.terminal()), None | Some(Runner::Gone)),
            None => matches!(
                self.terminals.runner(&active.terminal(), &active.workspace),
                Ok(Runner::Gone)
            ),
        }
    }

    /// Skip final checkpoint when the runner is already gone and the workspace directory does not exist on this host.
    fn skip_absent_workspace_checkpoint(
        &self,
        session: &SessionId,
        active: &mut Active,
        runner_already_gone: bool,
        report: &mut TickReport,
    ) -> bool {
        if !runner_already_gone || self.workspaces.is_mounted(&active.workspace) {
            return false;
        }
        report.warnings.push(format!(
            "{session}: runner is gone and workspace {} is absent on this host; ending \
             execution without final checkpoint",
            active.workspace
        ));
        let suffix = "workspace absent on this host (skipped final checkpoint)";
        active.follow.evidence = Some(match active.follow.evidence.take() {
            Some(prev) if !prev.contains(suffix) => format!("{prev}; {suffix}"),
            Some(prev) => prev,
            None => suffix.to_string(),
        });
        true
    }

    /// The last of an end, from its recorded `execution.unmounting` (the
    /// terminal is gone): the workspace unmounted (an absent one is no
    /// failure) and `execution.ended` recorded.
    fn finish_end(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &Active,
        ending: Ending,
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        let (cause, exit_code, signal) = ending;
        if let Err(error) = self.workspaces.unmount(&active.workspace) {
            report
                .warnings
                .push(format!("unmount {}: {error}", active.workspace));
        }
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:ended", active.execution_id)),
            EventKind::ExecutionEnded {
                cause,
                exit_code,
                signal,
                evidence: active.follow.evidence.clone(),
            },
        )?;
        Ok(true)
    }
}
