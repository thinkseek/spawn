//! The texts a worker is given: a task's prompt, a resident's role, a
//! revision, and the report contract.

use super::REPORT;
use super::rows::TaskRow;

/// The line every task's prompt carries about databases and credentials.
/// The Bridge sets `SPAWN_TEST_DATABASE_URL` to the fleet's own test server
/// (`SPAWN_FLEET_TEST_DATABASE_URL`); without one a worker went looking for
/// a database in the loop's environment file (2026-11-08). Its second
/// sentence says what to do instead of what the engines' settings refuse
/// (`CREDENTIAL_DENY`): a deny rule carries no message of its own.
pub(crate) const CREDENTIALS_LINE: &str = "Your test database is $SPAWN_TEST_DATABASE_URL; never \
read any credential file, never put a URL on a command line, never print or echo it. A command \
that prints the whole environment, lists processes with their arguments, reads a credential file \
or holds a URL with its password is refused: the variable is already in your environment; name it \
($SPAWN_TEST_DATABASE_URL), never expand or print it; find a process with `pgrep -f` (pids only) \
or `ps -p <pid>`, in a command of its own.";

/// The line every task's prompt carries about other processes: a resident
/// killed a ccd's test run with `pkill -f 'cargo test'` (2026-11-08); the
/// engines' settings deny killing by pattern too (`CREDENTIAL_DENY`).
pub(crate) const PROCESSES_LINE: &str =
    "Never kill a process you did not start; stop your own background jobs by their id.";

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

/// The full prompt that starts a task in a new or resumed session.
pub(crate) fn task_prompt(task: &TaskRow) -> String {
    let role = match (&task.resident, &task.charter) {
        (Some(name), Some(charter)) => resident_role(name, charter),
        _ => "You are a Spawn worker started for one task. Work only on it.".to_string(),
    };
    format!(
        "{role}\n\nMission #{}: {}\n\nTask #{}:\n{}\n\n{CREDENTIALS_LINE}\n{PROCESSES_LINE}\n\n{}",
        task.mission_id,
        task.mission_text,
        task.id,
        task.brief,
        report_contract()
    )
}

/// What a live worker gets typed for a task: a new task, or a revision. A
/// revision opens with a header no one can read as the answer to a question
/// the worker left open (it may be typed at a BLOCKED worker's prompt).
pub(super) fn typed(task: &TaskRow) -> String {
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
    let prompt = task_prompt(task);
    if task.is_revision() {
        format!("{prompt}\n\n{}", typed(task))
    } else {
        prompt
    }
}

/// `text` on one line, cut to `limit` characters.
pub(crate) fn one_line(text: &str, limit: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        flat
    } else {
        format!("{}…", flat.chars().take(limit).collect::<String>())
    }
}
