//! Ending an execution: the final checkpoint, a gone runner, and the end

use super::active::{Active, Ending};
use super::config::{END_ATTEMPTS, END_RETRY_MS};
use super::report::TickReport;
use super::state::Bridge;
use crate::event::{CheckpointReason, EventKind, Source};
use crate::id::{AgentId, SessionId};
use crate::port::{Runner, StoreError};

impl Bridge {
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
        if active.unmounting {
            if self.kill_waits(active) {
                return Ok(false);
            }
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
        if !self.record_waiting_commits(session, report)? {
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
        if self.kill_waits(active) {
            return Ok(false);
        }
        active.follow.end_tried_at = Some(now);
        let runner_already_gone = self.runner_is_gone(active);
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
        self.keep_archive(agent_id, session, active, false, report)?;
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:unmounting", active.execution_id)),
            EventKind::ExecutionUnmounting {},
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

    fn runner_is_gone(&self, active: &Active) -> bool {
        match self.runners.as_ref() {
            Some(runners) => matches!(runners.get(&active.terminal()), None | Some(Runner::Gone)),
            None => matches!(
                self.ask_runner(&active.terminal(), &active.workspace),
                Ok(Runner::Gone)
            ),
        }
    }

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
