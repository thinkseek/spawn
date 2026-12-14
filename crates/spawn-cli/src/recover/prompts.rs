//! Recovery prompt text for handoff, resume, and input nudges.

use spawn_core::mission::TaskState;

use super::facts::{CauseExt, Interrupted};
use super::step::One;
use crate::{deliver, supervise};

pub(super) const CANCELLED_REVIVAL: &str = "Spawn resumed your engine: your last turn was stopped because its task was cancelled. Do not continue that task and do not write a report for it. Wait at your prompt: Spawn's notice of the cancel and your next task come next.";

fn describe(record: &Interrupted) -> String {
    let parts: Vec<String> = [
        "exit_code",
        "signal",
        "status",
        "text",
        "command_id",
        "free_bytes",
    ]
    .iter()
    .filter(|k| !record.evidence[**k].is_null())
    .map(|k| format!("{k} {}", record.evidence[*k]))
    .collect();
    let cause = record.cause.name();
    if parts.is_empty() {
        cause.to_string()
    } else {
        format!("{cause}: {}", deliver::one_line(&parts.join(", "), 300))
    }
}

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

pub(super) fn input_text_for(last: &Interrupted) -> String {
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

impl One<'_> {
    pub(super) fn handoff_prompt(&self, last: &Interrupted) -> (String, Option<String>) {
        let head = self
            .row
            .head
            .as_ref()
            .map_or_else(String::new, |h| format!(" (its head is {h})"));
        let interruption = handoff_interruption(last, &head);
        if self.row.session_id == supervise::SUPERVISOR_SESSION {
            let supervise::Charter { text, hash } = supervise::Charter::deployed(self.spawn);
            return (
                format!("{text}{}{interruption}", supervise::handoff(self.store)),
                Some(hash),
            );
        }
        let task = self
            .work
            .tasks
            .iter()
            .rfind(|t| t.session_id == self.row.session_id);
        if let Some(t) = task.filter(|t| {
            t.contract.is_some() && matches!(t.state, TaskState::Delivered | TaskState::Revise)
        }) {
            return (deliver::task_prompt_with(t, &[&interruption]), None);
        }
        if let Some(charter) = self.residents.get(&self.row.session_id) {
            let name = self.row.session_id.trim_start_matches("session_resident_");
            return (
                format!("{}{interruption}", deliver::resident_role(name, charter)),
                None,
            );
        }
        let prompt = task.map_or_else(
            || format!("You are a Spawn worker. Continue your task.{interruption}"),
            |t| deliver::task_prompt_with(t, &[&interruption]),
        );
        (prompt, None)
    }
}
