//! Worker prompt text, report contract, and bounded contracted-task stubs.

use spawn_postgres::HeldContract;

use super::REPORT;
use super::state::{Restart, TaskRow};
pub(crate) use crate::text_util::one_line;

pub(crate) const CREDENTIALS_LINE: &str = "Your test database is $SPAWN_TEST_DATABASE_URL; never \
read any credential file, never put a URL on a command line, never print or echo it. A command \
that prints the whole environment, lists processes with their arguments, reads a credential file \
or holds a URL with its password is refused: the variable is already in your environment; name it \
($SPAWN_TEST_DATABASE_URL), never expand or print it; find a process with `pgrep -f` (pids only) \
or `ps -p <pid>`, in a command of its own.";

pub(crate) const PROCESSES_LINE: &str =
    "Never kill a process you did not start; stop your own background jobs by their id.";

pub(crate) const STUB_CAP: usize = 2 * 1024;
pub(crate) const CONTRACT_FILE: &str = ".spawn/context/contract.json";
pub(crate) const CONTEXT_DIR: &str = ".spawn/context";
pub(crate) const HANDOFF: &str = spawn_core::coord::handoff::HANDOFF_PATH;

const BINDING_MARK: &str = ") has a contract, revision ";
const SEPARATOR: &str = "\n\n";
const GOAL: &str = "Goal (cut; the contract has it whole): ";
const OPENING_RESERVE: usize = 200;

#[cfg(test)]
pub(crate) fn record_file(digest: &spawn_core::coord::Sha256) -> String {
    format!(
        "{CONTEXT_DIR}/{}",
        super::context_pack::record_entry(digest)
    )
}

pub(crate) fn binding(task: i64, mission: i64, held: &HeldContract) -> String {
    format!(
        "Task #{task} (mission #{mission}{BINDING_MARK}{}: {}.",
        held.revision, held.digest
    )
}

pub(crate) fn claimed_binding(prompt: &str) -> Option<&str> {
    let line = prompt.split('\n').next()?;
    (line.starts_with("Task #") && line.contains(BINDING_MARK)).then_some(line)
}

fn delta(held: &HeldContract) -> String {
    let bundle = held.contract.context.bundle;
    match held.prior_bundle {
        None => format!("{bundle}, the first this session holds"),
        Some(prior) if prior == bundle => format!("{bundle}, unchanged since you held it"),
        Some(prior) => format!("{bundle}, new since {prior}, the one you held: read its record"),
    }
}

fn cut(text: &str, room: usize) -> String {
    let flat = one_line(text, usize::MAX);
    if flat.len() <= room {
        return flat;
    }
    let Some(keep) = room.checked_sub('…'.len_utf8()) else {
        return String::new();
    };
    let mut end = keep;
    while !flat.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &flat[..end])
}

fn fit(room: &mut usize, label: &str, text: &str) -> Option<String> {
    let part = cut(text, room.saturating_sub(SEPARATOR.len() + label.len()));
    if part.is_empty() {
        return None;
    }
    let part = format!("{label}{part}");
    *room = room.saturating_sub(SEPARATOR.len() + part.len());
    Some(part)
}

pub(crate) fn stub(
    opening: &str,
    task: i64,
    mission: i64,
    held: &HeldContract,
    notes: &[&str],
) -> String {
    let binding = binding(task, mission, held);
    let intro = format!(
        "Read `{CONTRACT_FILE}` first (its sha256 is that digest): its goal, non-goals, leases \
(the only paths you may change), invariants and acceptance are the task. Records it names are in \
`{CONTEXT_DIR}/records/<hex>.json`. Context bundle: {} (through event {}).",
        delta(held),
        held.contract.context.through_event,
    );
    let tail = format!(
        "{CREDENTIALS_LINE}\n{PROCESSES_LINE}\n\nWhen done or blocked, write `{HANDOFF}` once: \
JSON {{\"contract\":\"<digest>\",\"outcome\":{{\"type\":\"done\"}}|\
{{\"type\":\"blocked\",\"on\":[...]}}|{{\"type\":\"failed\",\"failure\":...}},\
\"summary\":\"...\",\"facts\":[{{\"claim\":\"...\",\"evidence\":{{\"type\":\"blob\",\
\"path\":\"<file>\"}}|{{\"type\":\"test\",\"name\":\"...\",\"passed\":true}}|\
{{\"type\":\"check\",\"name\":\"...\",\"passed\":true}}}}],\"artifacts\":[\"<file>\"],\
\"open\":[]}}. Spawn seals it before any gate. Stop and wait."
    );
    let mut room =
        STUB_CAP.saturating_sub(binding.len() + intro.len() + tail.len() + 2 * SEPARATOR.len());
    let reserve = if opening.is_empty() {
        0
    } else {
        (SEPARATOR.len() + opening.len())
            .min(OPENING_RESERVE)
            .min(room)
    };
    let mut notes_room = room - reserve;
    let mut kept = Vec::new();
    for (index, note) in notes.iter().enumerate() {
        let share = notes_room / (notes.len() - index);
        let mut left = share;
        kept.extend(fit(&mut left, "", note));
        notes_room -= share - left;
    }
    room = notes_room + reserve;
    let opening = fit(&mut room, "", opening);
    let intent = held.contract.intent.as_ref().and_then(|spec| {
        fit(
            &mut room,
            "Intent: ",
            &spawn_core::coord::render_worker_intent_brief(spec, 220),
        )
    });
    let goal = fit(&mut room, GOAL, held.contract.goal.as_str());
    let mut parts = vec![binding];
    parts.extend(opening);
    parts.push(intro);
    parts.extend(goal);
    parts.extend(intent);
    parts.extend(kept);
    parts.push(tail);
    parts.join(SEPARATOR)
}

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

pub(crate) fn resident_role(name: &str, charter: &str) -> String {
    format!(
        "You are `{name}`, a long-lived resident worker of Spawn. Your charter:\n{charter}\n\n\
Tasks inside your charter arrive one at a time; keep what you learn about your domain."
    )
}

fn role(task: &TaskRow) -> String {
    match (&task.resident, &task.charter) {
        (Some(name), Some(charter)) => resident_role(name, charter),
        _ => "You are a Spawn worker started for one task. Work only on it.".to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Start,
    Resume,
    Typed,
}

fn revision_header(task: i64) -> String {
    format!(
        "[Review of your report on task #{task} — this is not an answer to any question you asked]"
    )
}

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

pub(crate) fn task_prompt(task: &TaskRow) -> String {
    if let Some(held) = &task.contract {
        return contracted(task, held, Delivery::Start, &[]);
    }
    format!(
        "{}\n\nMission #{}: {}\n\nTask #{}:\n{}\n\n{CREDENTIALS_LINE}\n{PROCESSES_LINE}\n\n{}",
        role(task),
        task.mission_id,
        task.mission_text,
        task.id,
        task.brief,
        report_contract()
    )
}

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

pub(crate) fn restart_prompt(task: &TaskRow, restart: &Restart) -> String {
    let by = restart.by.as_deref().unwrap_or("the owner");
    let reason = restart
        .reason
        .as_deref()
        .map_or_else(|| "no reason given".to_string(), |t| one_line(t, 500));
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
