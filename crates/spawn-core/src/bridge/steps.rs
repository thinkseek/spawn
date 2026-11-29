//! A start's steps after its mount: whether it started and which step is
//! next.

use super::active::Active;
use super::input_rules::MAY_HAVE_TYPED;
use super::state::{Bridge, Handled};
use super::steps_state::{Steps, Typing};
use crate::command::{Claimed, Outcome};
use crate::event::{CommandStep, EventKind, Source};
use crate::id::{ExecutionId, WorkspaceId};
use crate::port::{Runner, StoreError};

impl Bridge {
    /// A retried Start or Resume whose execution the log already records
    /// (the tick that handled it died, or its finish failed): go on from
    /// what the log says it did. An engine whose terminal is gone ends as
    /// lost on the next tick; a prompt is typed only when the log shows it
    /// was not ([`SessionView::typing`](super::view::SessionView::typing)), and an engine whose prompt may or
    /// may not have arrived is ended rather than typed into again or left
    /// waiting at an empty prompt.
    fn go_on_starting(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        prompt: &str,
    ) -> Result<Handled, StoreError> {
        let finished = |outcome| Ok(Handled::Finished(outcome));
        // Nothing is typed into a terminal that does not host the runner.
        match self.terminals.runner(&active.terminal(), &active.workspace) {
            Ok(Runner::Running) => {}
            Ok(Runner::Gone) => {
                return finished(Outcome::Failed(format!(
                    "{}: the engine's terminal is gone; the execution ends as lost",
                    claimed.session_id
                )));
            }
            Ok(Runner::Untracked(seen)) => {
                return finished(Outcome::Failed(format!(
                    "{}: {seen}; the execution ends as lost",
                    claimed.session_id
                )));
            }
            Err(error) => {
                return finished(Outcome::Failed(format!(
                    "runner {}: {error}",
                    active.terminal()
                )));
            }
        }
        if prompt.is_empty() {
            return finished(Outcome::Succeeded);
        }
        match self.typing_of(claimed, &active.execution_id) {
            Typing::Done => finished(Outcome::Succeeded),
            Typing::Unknown => self
                .abandon(
                    claimed,
                    active,
                    format!("the prompt {MAY_HAVE_TYPED}"),
                    false,
                )
                .map(Handled::Finished),
            Typing::Due => self.prompt_engine(claimed, active, prompt),
        }
    }

    /// What a Start or Resume does when the session already runs an
    /// execution or this command's ran: it goes on with its own execution
    /// ([`Self::go_on_starting`]) and refuses otherwise. `None` when it
    /// starts afresh.
    pub(super) fn started_before(
        &mut self,
        claimed: &Claimed,
        prompt: &str,
    ) -> Option<Result<Handled, StoreError>> {
        if let Some(active) = self.running(&claimed.session_id) {
            if active.execution_id == ExecutionId::for_command(claimed.command_id) {
                return Some(self.go_on_starting(claimed, &active, prompt));
            }
            return Some(Ok(Handled::Finished(Outcome::Failed(format!(
                "{} already runs an execution",
                claimed.session_id
            )))));
        }
        self.recorded_steps(claimed).started.then(|| {
            Ok(Handled::Finished(Outcome::Failed(format!(
                "{}: this command's execution already ran and ended",
                claimed.session_id
            ))))
        })
    }

    /// The command's recorded steps.
    pub(super) fn recorded_steps(&self, claimed: &Claimed) -> Steps {
        self.sessions
            .get(&claimed.session_id)
            .and_then(|view| view.steps.get(&claimed.command_id))
            .cloned()
            .unwrap_or_default()
    }

    /// Whether the command's typing into `execution` is due, done or unknown.
    pub(super) fn typing_of(&self, claimed: &Claimed, execution: &ExecutionId) -> Typing {
        self.sessions
            .get(&claimed.session_id)
            .map_or(Typing::Due, |view| {
                view.typing(claimed.command_id, execution)
            })
    }

    /// Record a step of the command being handled, once (keyed by command
    /// and step).
    pub(super) fn step(
        &self,
        claimed: &Claimed,
        execution: Option<&ExecutionId>,
        step: CommandStep,
        workspace: Option<&WorkspaceId>,
    ) -> Result<(), StoreError> {
        let name = match step {
            CommandStep::Mounted => "mounted",
            CommandStep::MountReleased => "mount_released",
            CommandStep::Typing => "typing",
            CommandStep::Typed => "typed",
            CommandStep::Waiting => "waiting",
            CommandStep::Pressing => "pressing",
            CommandStep::Pressed => "pressed",
            CommandStep::PressAborted => "press_aborted",
        };
        self.append(
            &claimed.agent_id,
            &claimed.session_id,
            execution,
            Source::Bridge,
            Some(format!("{}:{name}", claimed.command_id)),
            EventKind::CommandStepped {
                command_id: claimed.command_id,
                step,
                workspace: workspace.cloned(),
            },
        )
    }
}
