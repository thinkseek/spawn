//! The texts a worker is given: a task's prompt, a resident's role, a
//! revision, a restart, and the report contract. A contracted task's
//! prompt is a bounded stub that names its contract instead
//! ([`super::stub`]), a restart's included.

use spawn_postgres::HeldContract;

use super::REPORT;
pub(crate) use super::lines::{CREDENTIALS_LINE, PROCESSES_LINE, one_line};
use super::rows::{Restart, TaskRow};
use super::stub::{HANDOFF, stub};

/// How every task asks to be reported on.
pub(super) fn report_contract() -> String {
    format!(
        "When the task is finished, or you cannot go on, write `{REPORT}` \
at the root of your workspace with three sections: `## Outcome` (done, blocked or failed, in one \
line), `## What changed` (files, commits, results) and `## Open issues`. Write it once, at the \
end, when everything (your checks and tests included) is done: Spawn takes the file as your report \
as soon as your turn stops, so draft anywhere else (`.spawn/draft.md` is never committed), never \
as a template in `{REPORT}`. A report with a placeholder (PENDING_ and capitals, a line that is \
only (pending), TBD or TODO) or an Outcome that says draft or in progress is not taken. Then stop \
and wait. Do not start other work. If a person must decide something, say so in the report."
    )
}

/// Who a resident is, for every prompt that starts its session.
pub(crate) fn resident_role(name: &str, charter: &str) -> String {
    format!(
        "You are `{name}`, a long-lived resident worker of Spawn. Your charter:\n{charter}\n\n\
Tasks inside your charter arrive one at a time; keep what you learn about your domain."
    )
}

/// Who the worker of `task` is, for a prompt that starts its session.
fn role(task: &TaskRow) -> String {
    match (&task.resident, &task.charter) {
        (Some(name), Some(charter)) => resident_role(name, charter),
        _ => "You are a Spawn worker started for one task. Work only on it.".to_string(),
    }
}

/// How a contracted task's text reaches its worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The first prompt of a new session.
    Start,
    /// The prompt of a resumed session.
    Resume,
    /// Typed into a live worker.
    Typed,
}

/// The text that delivers the contracted `task` under `held` by
/// `delivery`, within the stub's bound ([`stub`]): who the worker is (or
/// what is typed), a revision's review, and `notes` (what a fork or a
/// merge of main did) after it.
pub(crate) fn contracted(
    task: &TaskRow,
    held: &HeldContract,
    delivery: Delivery,
    notes: &[&str],
) -> String {
    let opening = match delivery {
        Delivery::Start | Delivery::Resume => role(task),
        Delivery::Typed if task.is_revision() => revision_header(task.id),
        Delivery::Typed => "New task.".to_string(),
    };
    let review = task.is_revision().then(|| {
        format!(
            "Task #{} was sent back by the supervisor: «{}». Fix it under your contract, then \
             rewrite `{HANDOFF}` once, when everything is done.",
            task.id,
            task.review_note.as_deref().unwrap_or("see the review")
        )
    });
    let mut all: Vec<&str> = review.iter().map(String::as_str).collect();
    all.extend_from_slice(notes);
    stub(&opening, task.id, task.mission_id, held, &all)
}

/// The full prompt that starts a task in a new or resumed session: a
/// contracted task's is its stub ([`contracted`]).
pub(crate) fn task_prompt(task: &TaskRow) -> String {
    if let Some(held) = &task.contract {
        return contracted(task, held, Delivery::Start, &[]);
    }
    let role = role(task);
    format!(
        "{role}\n\nMission #{}: {}\n\nTask #{}:\n{}\n\n{CREDENTIALS_LINE}\n{PROCESSES_LINE}\n\n{}",
        task.mission_id,
        task.mission_text,
        task.id,
        task.brief,
        report_contract()
    )
}

/// [`task_prompt`] with `notes` after it (what a new native session is told
/// of the session it replaces): a contracted task's go inside its stub's
/// bound, as its notes, so the start stays within [`super::stub::STUB_CAP`]
/// and opens with one binding; a brief-only task's follow its prompt.
pub(crate) fn task_prompt_with(task: &TaskRow, notes: &[&str]) -> String {
    if let Some(held) = &task.contract {
        return contracted(task, held, Delivery::Start, notes);
    }
    let mut prompt = task_prompt(task);
    for note in notes {
        prompt.push_str(note);
    }
    prompt
}

/// What a live worker gets typed for a task: a new task, or a revision. A
/// revision opens with a header no one can read as the answer to a question
/// the worker left open (it may be typed at a BLOCKED worker's prompt).
pub(super) fn typed(task: &TaskRow) -> String {
    if let Some(held) = &task.contract {
        return contracted(task, held, Delivery::Typed, &[]);
    }
    if task.is_revision() {
        format!(
            "{}\nTask #{} was sent back by the supervisor: {}\nFix it, then rewrite `{REPORT}` \
             once, when everything is done (draft anywhere else).",
            revision_header(task.id),
            task.id,
            task.review_note.as_deref().unwrap_or("see the review")
        )
    } else {
        format!(
            "New task #{} for mission #{}: {}\n\nTask:\n{}\n\n{CREDENTIALS_LINE}\n{PROCESSES_LINE}\n\n{}",
            task.id,
            task.mission_id,
            task.mission_text,
            task.brief,
            report_contract()
        )
    }
}

/// The first line of every typed revision.
fn revision_header(task: i64) -> String {
    format!(
        "[Review of your report on task #{task} — this is not an answer to any question you asked]"
    )
}

/// The prompt that resumes a session for a task; a revision also carries
/// the reviewer's note.
pub(super) fn resume_prompt(task: &TaskRow) -> String {
    if let Some(held) = &task.contract {
        return contracted(task, held, Delivery::Resume, &[]);
    }
    let prompt = task_prompt(task);
    if task.is_revision() {
        format!("{prompt}\n\n{}", typed(task))
    } else {
        prompt
    }
}

/// What a restarted worker is told when its session is resumed: the
/// restart, who asked and why, and that its workspace is as it left it. A
/// contracted task's is its stub with the restart as its note ([`stub`]):
/// bounded, naming the contract it was rendered under, and asking for the
/// handoff, never a prose report.
pub(crate) fn restart_prompt(task: &TaskRow, restart: &Restart) -> String {
    let by = restart.by.as_deref().unwrap_or("the owner");
    let reason = restart
        .reason
        .as_deref()
        .map_or_else(|| "no reason given".to_string(), |text| one_line(text, 500));
    let header = format!(
        "[Task #{} restarted — this is the same task, not a new one]",
        task.id
    );
    let note = format!(
        "Spawn restarted your engine (restart {n} of task #{id}, asked by {by}: {reason}). Your \
previous execution was stopped and its work checkpointed; your workspace and this conversation \
are as you left them. Check where you were (a command that hung may have to be run differently) \
and continue task #{id} of mission #{mission}.",
        id = task.id,
        n = restart.n,
        mission = task.mission_id,
    );
    if let Some(held) = &task.contract {
        return stub(&header, task.id, task.mission_id, held, &[&note]);
    }
    format!("{header}\n{note} When it is done, write `{REPORT}` as the task asked, once.")
}
