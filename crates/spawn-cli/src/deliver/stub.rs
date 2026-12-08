//! The text that delivers a contracted task, at a start, a resume or
//! typed into a live worker: a stub of at most [`STUB_CAP`] bytes in all,
//! instead of the mission text, the brief and the report contract.
//!
//! The contract is the task. Its canonical bytes are written into the
//! worker's workspace as `.spawn/context/contract.json`, with every record
//! it names as `.spawn/context/records/<hex>.json`
//! ([`super::context_files`], [`super::context_pack`]),
//! never committed. The stub's first line is its binding ([`binding`]: the
//! task, the contract's revision and digest), the one place a start reads
//! the contract it was rendered under from ([`claimed_binding`]). It names
//! the contract's file, and the bundle's delta since the bundle the session
//! last held,
//! keeps [`CREDENTIALS_LINE`] and [`PROCESSES_LINE`] inline (the engines'
//! deny rules carry no message of their own) and says how to hand off
//! (`.spawn/handoff.json`, sealed by Spawn, [`super::handoffs`]): those
//! parts are always whole. What is left of the bound goes to the notes
//! that come with the delivery (a revision's review, what a merge of main
//! or a fork did), in equal shares, short of what the opening needs to be
//! read for what it is, then to who the worker is (a resident's charter
//! included), then to the goal, each cut to what is left.

use spawn_postgres::HeldContract;

use super::lines::{CREDENTIALS_LINE, PROCESSES_LINE, one_line};

/// The most bytes of a contracted task's stub.
pub(crate) const STUB_CAP: usize = 2 * 1024;

/// Where a worker finds its contract, relative to its workspace.
pub(crate) const CONTRACT_FILE: &str = ".spawn/context/contract.json";

/// The directory of the records a contract names.
pub(crate) const CONTEXT_DIR: &str = ".spawn/context";

/// Where a worker writes its handoff draft, relative to its workspace.
pub(crate) const HANDOFF: &str = spawn_core::coord::handoff::HANDOFF_PATH;

/// The file of the record `digest` in [`CONTEXT_DIR`]: its pack's entry
/// ([`super::context_pack::record_entry`], `records/<hex>.json`), as a
/// test finds it.
#[cfg(test)]
pub(crate) fn record_file(digest: &spawn_core::coord::Sha256) -> String {
    format!(
        "{CONTEXT_DIR}/{}",
        super::context_pack::record_entry(digest)
    )
}

/// The bundle's delta since the one the session held.
fn delta(held: &HeldContract) -> String {
    let bundle = held.contract.context.bundle;
    match held.prior_bundle {
        None => format!("{bundle}, the first this session holds"),
        Some(prior) if prior == bundle => format!("{bundle}, unchanged since you held it"),
        Some(prior) => format!("{bundle}, new since {prior}, the one you held: read its record"),
    }
}

/// What every binding holds between its task's mission and its revision.
const BINDING_MARK: &str = ") has a contract, revision ";

/// The first line of task `task`'s stub, of mission `mission`, under
/// `held`: the contract revision and digest it is delivered under. Every
/// stub opens with it, alone on its line, so a start's prompt names the
/// contract it was rendered under, and the start hook writes that
/// contract's files or none ([`super::start_hook`]).
pub(crate) fn binding(task: i64, mission: i64, held: &HeldContract) -> String {
    format!(
        "Task #{task} (mission #{mission}{BINDING_MARK}{}: {}.",
        held.revision, held.digest
    )
}

/// The binding `prompt` claims: its first line, when that reads as one
/// ([`binding`]); none when it claims no contract. Only that line counts:
/// a binding quoted anywhere after it (a charter, a goal, a note) claims
/// nothing.
pub(crate) fn claimed_binding(prompt: &str) -> Option<&str> {
    let line = prompt.split('\n').next()?;
    (line.starts_with("Task #") && line.contains(BINDING_MARK)).then_some(line)
}

/// Between two parts of a stub.
const SEPARATOR: &str = "\n\n";

/// What opens the goal's part.
const GOAL: &str = "Goal (cut; the contract has it whole): ";

/// The most of a stub's room its notes leave to its opening.
const OPENING_RESERVE: usize = 200;

/// The text that delivers task `task` of mission `mission` under `held`:
/// at most [`STUB_CAP`] bytes, whatever goes with it. Its binding (the
/// task, the contract's revision and digest), its intro (the contract's
/// file, the bundle's delta) and its tail ([`CREDENTIALS_LINE`],
/// [`PROCESSES_LINE`], how to hand off) are always whole; what is left goes
/// to `notes` first (a revision's review, what a merge of main or a fork
/// did), in equal shares, short of up to [`OPENING_RESERVE`] bytes kept for
/// `opening` (who the worker is, or what is typed), then to `opening`, then
/// to the goal, each cut to one line and to what is left, or left out. Read
/// in the order binding, opening, intro, goal, notes, tail.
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
`{CONTEXT_DIR}/records/<hex>.json`. Context bundle: {delta} (through event {through}).",
        delta = delta(held),
        through = held.contract.context.through_event,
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
    // Notes go first, but never take what the opening needs to be read
    // for what it is (a revision's header, who the worker is).
    let reserve = if opening.is_empty() {
        0
    } else {
        (SEPARATOR.len() + opening.len())
            .min(OPENING_RESERVE)
            .min(room)
    };
    // Each note gets an equal share of what is left, and what one leaves
    // of its share goes to the notes after it.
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
    let goal = fit(&mut room, GOAL, held.contract.goal.as_str());
    let mut parts = vec![binding];
    parts.extend(opening);
    parts.push(intro);
    parts.extend(goal);
    parts.extend(kept);
    parts.push(tail);
    parts.join(SEPARATOR)
}

/// `text` after `label`, as one part of a stub, cut to what `room` leaves
/// (and taken from it, with its separator); none when nothing of it fits.
fn fit(room: &mut usize, label: &str, text: &str) -> Option<String> {
    let part = cut(text, room.saturating_sub(SEPARATOR.len() + label.len()));
    if part.is_empty() {
        return None;
    }
    let part = format!("{label}{part}");
    *room = room.saturating_sub(SEPARATOR.len() + part.len());
    Some(part)
}

/// `text` on one line, cut to at most `room` bytes on a character
/// boundary (an ellipsis, three bytes, marking a cut).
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
