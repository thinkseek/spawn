//! What the agent is told: the revival's text, the nudge, and a handoff's
//! prompt, each naming the interruption.

use spawn_core::mission::TaskState;

use super::names::CauseExt;
use super::one::One;
use super::records::Interrupted;
use crate::{deliver, supervise};

/// What a handoff's new native session is told of the interruption `last`,
/// after its role or brief; `head` names the branch's head. The handoff
/// after a cancelled task's Stop does not tell it to carry on.
pub(super) fn handoff_interruption(last: &Interrupted, head: &str) -> String {
    let then = if last.is_cancelled_stop() {
        "Your last turn was stopped because its task was cancelled. Do not continue that task \
         and do not write a report for it. Wait at your prompt: Spawn's notice of the cancel \
         and your next task come next."
    } else {
        "The work is in the workspace to continue, not to redo: read what is there and carry on."
    };
    format!(
        "\n\nYour previous native session could not go on: {} ({}). This is a new native \
         session in the same Spawn session, workspace and branch{head}. {then}",
        last.cause.name(),
        describe(last)
    )
}

/// What the revival after a cancelled task's Stop types or resumes with:
/// the dispatcher's notice names the task; until it comes, nothing is to be
/// continued.
pub(super) const CANCELLED_REVIVAL: &str = "Spawn resumed your engine: your last turn was stopped because its task was cancelled. Do not continue that task and do not write a report for it. Wait at your prompt: Spawn's notice of the cancel and your next task come next.";

pub(super) fn resume_text_for(execution_id: &str, last: &Interrupted) -> String {
    if last.is_cancelled_stop() {
        return CANCELLED_REVIVAL.to_string();
    }
    format!(
        "Spawn restarted your engine: execution {execution_id} {} ({}). Continue your task from where \
         you were; what you did is in your workspace.",
        last.cause.name(),
        describe(last)
    )
}

impl One<'_> {
    /// What the agent is told when its engine is resumed or nudged: the
    /// interruption, by its cause and evidence, and that its work is where
    /// it left it.
    pub(super) fn resume_text(&self, last: &Interrupted) -> String {
        resume_text_for(&self.execution.id, last)
    }

    pub(super) fn input_text(last: &Interrupted) -> String {
        if last.is_cancelled_stop() {
            return CANCELLED_REVIVAL.to_string();
        }
        format!(
            "Spawn: the {} that stopped your last turn is over ({}). Continue your task from \
             where you were; the work is in your workspace.",
            last.cause.name().replace('_', " "),
            describe(last)
        )
    }

    /// The prompt of a handoff: the task's brief (a resident's role, the
    /// supervisor's charter and summary), the interruption, the branch's
    /// head, and that the work is in the workspace to continue.
    pub(super) fn handoff_prompt(&self, last: &Interrupted) -> (String, Option<String>) {
        let head = self
            .row
            .head
            .as_ref()
            .map_or_else(String::new, |head| format!(" (its head is {head})"));
        let interruption = handoff_interruption(last, &head);
        if self.row.session_id == supervise::SUPERVISOR_SESSION {
            let supervise::Charter { text, hash } = supervise::Charter::deployed(self.spawn);
            let summary = supervise::handoff(self.store);
            return (format!("{text}{summary}{interruption}"), Some(hash));
        }
        // A worker holding a contracted task (a resident's included) gets
        // its stub, the interruption one of its notes: one binding, within
        // the stub's bound, which the revival's header never doubles
        // (`deliver::under_held_contract`).
        if let Some(task) = self.row_task().filter(|task| {
            task.contract.is_some()
                && matches!(task.state, TaskState::Delivered | TaskState::Revise)
        }) {
            return (deliver::task_prompt_with(task, &[&interruption]), None);
        }
        if let Some(charter) = self.residents.get(&self.row.session_id) {
            let name = self
                .row
                .session_id
                .trim_start_matches("session_resident_")
                .to_string();
            return (
                format!("{}{interruption}", deliver::resident_role(&name, charter)),
                None,
            );
        }
        let prompt = self.row_task().map_or_else(
            || format!("You are a Spawn worker. Continue your task.{interruption}"),
            |task| deliver::task_prompt_with(task, &[&interruption]),
        );
        (prompt, None)
    }

    /// The session's latest delivered task, if any.
    fn row_task(&self) -> Option<&crate::deliver::TaskRow> {
        self.work
            .tasks
            .iter()
            .rfind(|task| task.session_id == self.row.session_id)
    }
}

/// The event details of the interruption `record`, one line: what the agent
/// is told and the log shows.
fn describe(record: &Interrupted) -> String {
    let evidence = &record.evidence;
    let parts: Vec<String> = [
        "exit_code",
        "signal",
        "status",
        "text",
        "command_id",
        "free_bytes",
    ]
    .iter()
    .filter_map(|key| {
        let value = &evidence[*key];
        (!value.is_null()).then(|| format!("{key} {value}"))
    })
    .collect();
    let cause = record.cause.name();
    if parts.is_empty() {
        cause.to_string()
    } else {
        format!(
            "{cause}: {}",
            crate::deliver::one_line(&parts.join(", "), 300)
        )
    }
}
