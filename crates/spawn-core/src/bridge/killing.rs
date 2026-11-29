//! The terminal kill of an ending execution, a failed end and a stall.

use std::sync::Arc;

use super::active::Active;
use super::config::{END_ATTEMPTS, END_RETRY_MS};
use super::follow::{KILL_IN_LINE, Killing};
use super::report::TickReport;
use super::state::Bridge;
use crate::event::{EndCause, EventKind, Source};
use crate::id::{AgentId, SessionId};
use crate::port::{StoreError, TerminalError};

impl Bridge {
    /// Kill `active`'s terminal ([`TerminalHost::terminate`](crate::port::TerminalHost::terminate)): its result,
    /// or `None` while it still waits for the engine's processes to exit.
    ///
    /// A host whose kill waits (tmux: until every process of the session is
    /// gone, up to its bound) has it run on a thread of its own, so the
    /// Bridge's loop goes on with every other session meanwhile (P7: the
    /// loop is serial, and a stop held it up to 7 s). The end waits for it
    /// in line for [`KILL_IN_LINE`] only, and otherwise reads it again at
    /// its next attempt (`active.follow.killing`), each tick. Each kill's
    /// wait goes in the tick's notes: how long ends take, measured live.
    pub(super) fn kill(
        &self,
        session: &SessionId,
        active: &mut Active,
        report: &mut TickReport,
    ) -> Option<Result<(), TerminalError>> {
        let terminal = active.terminal();
        let (result, waited) = if self.terminals.terminate_waits() {
            // A kill already under way is read without waiting: it had its
            // time in line when it started.
            let pending = active.follow.killing.take();
            let in_line = if pending.is_some() {
                std::time::Duration::ZERO
            } else {
                KILL_IN_LINE
            };
            let killing = pending.unwrap_or_else(|| {
                let killing = Killing {
                    done: Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new())),
                };
                let done = Arc::clone(&killing.done);
                let terminals = Arc::clone(&self.terminals);
                let (name, workspace) = (terminal.clone(), active.workspace.clone());
                let thread = std::thread::spawn(move || {
                    let started = std::time::Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        terminals.terminate(&name, &workspace)
                    }))
                    .unwrap_or_else(|_| Err(TerminalError("the kill panicked".to_string())));
                    let (slot, ready) = &*done;
                    *slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((result, started.elapsed()));
                    ready.notify_all();
                });
                let mut threads = self
                    .kill_threads
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                threads.retain(|thread| !thread.is_finished());
                threads.push(thread);
                killing
            });
            let (slot, ready) = &*killing.done;
            let guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (mut guard, _) = ready
                .wait_timeout_while(guard, in_line, |slot| slot.is_none())
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(killed) = guard.take() else {
                drop(guard);
                active.follow.killing = Some(killing);
                return None;
            };
            killed
        } else {
            let started = std::time::Instant::now();
            // The host ends the processes left beneath the workspace too (a
            // daemon the engine detached), by pid, before it returns: the
            // straggler check runs before the final checkpoint below.
            let result = self.terminals.terminate(&terminal, &active.workspace);
            (result, started.elapsed())
        };
        report.notes.push(format!(
            "{session}: the kill of {terminal} waited {} ms for its processes{}",
            waited.as_millis(),
            if result.is_ok() { "" } else { ", and failed" }
        ));
        Some(result)
    }

    /// Whether the end's last kill failed within [`END_RETRY_MS`]: the next
    /// kill waits for it.
    pub(super) fn kill_waits(&self, active: &Active) -> bool {
        let now = self.clock.now().0;
        active
            .follow
            .kill_failed_at
            .is_some_and(|at| now.saturating_sub(at) < END_RETRY_MS)
    }

    /// One end attempt failed, at its kill (`checkpoint` false: the runner
    /// outlived it) or at its final checkpoint: counted, said, and at
    /// [`END_ATTEMPTS`] the end is stalled. The workspace stays mounted.
    pub(super) fn end_failed(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &mut Active,
        failure: (bool, String),
        report: &mut TickReport,
    ) -> Result<bool, StoreError> {
        let (checkpoint, error) = failure;
        active.follow.end_error = Some(error.clone());
        active.follow.end_failures = active.follow.end_failures.saturating_add(1);
        let failures = active.follow.end_failures;
        let what = if checkpoint {
            "final checkpoint failed"
        } else {
            "the runner outlived its kill"
        };
        if failures < END_ATTEMPTS {
            report.warnings.push(format!(
                "{session}: {what} ({failures} of {END_ATTEMPTS}); the workspace stays mounted \
                 and the end is tried again"
            ));
        } else if failures == END_ATTEMPTS {
            self.stall(agent_id, session, active, (checkpoint, error), report)?;
        }
        Ok(false)
    }

    /// The end failed [`END_ATTEMPTS`] times (its final checkpoint, or its
    /// kill, which the runner outlived): record `execution.end_stalled` and
    /// warn, once. The workspace stays, with all of the engine's work.
    pub(super) fn stall(
        &self,
        agent_id: &AgentId,
        session: &SessionId,
        active: &Active,
        failure: (bool, String),
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let (checkpoint, error) = failure;
        report.warnings.push(if checkpoint {
            format!(
                "{session}: FINAL CHECKPOINT FAILED {END_ATTEMPTS} TIMES; the terminal is down, \
                 {} STAYS MOUNTED with everything it holds and the checkpoint is retried every \
                 {} s. Fix the cause ({error}); a discard command gives the uncommitted work up",
                active.workspace,
                END_RETRY_MS / 1000
            )
        } else {
            format!(
                "{session}: THE RUNNER OUTLIVED ITS KILL {END_ATTEMPTS} TIMES; {} STAYS MOUNTED \
                 and is not checkpointed while something of the engine's may still write there; \
                 the kill is retried every {} s. Find what keeps running ({error})",
                active.workspace,
                END_RETRY_MS / 1000
            )
        });
        let (cause, exit_code, _) = active.reported_end.unwrap_or((EndCause::Lost, None, None));
        self.append(
            agent_id,
            session,
            Some(&active.execution_id),
            Source::Bridge,
            Some(format!("{}:end_stalled", active.execution_id)),
            EventKind::ExecutionEndStalled {
                cause,
                exit_code,
                failures: END_ATTEMPTS,
                error,
            },
        )
    }
}
