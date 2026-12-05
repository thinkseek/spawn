//! The dispatcher's answer to drift (`task.drifted`, written by the
//! integrator when main moves and by [`crate::drift::checkpoints`] when a
//! sibling checkpoints): one answer per task, from its pending drifts
//! (those under its latest contract, while it is open), most disruptive
//! first ([`answers`]):
//!
//! - `Replan`: nothing more is typed for the drift, and the supervisor gets
//!   a structured digest item ([`Why::Drift`], [`escalations`]) until it
//!   writes the contract's next revision or cancels the task;
//! - `Rebase`, not merged yet: main is merged into the worker's workspace
//!   at its next idle prompt (`main_merge::merge_main`, a `base_merged`
//!   checkpoint), never typed;
//! - `RefreshFacts`, the task's latest drift: one note typed at its next
//!   idle prompt naming the new context bundle (folded and kept in the
//!   context store), keyed `drift-note-<task>-<event>`.
//!
//! Every answer rests on records: a merge since the drift ends a rebase,
//! a note's key ends its refresh, a new revision ends them all.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use spawn_core::command::CommandAction;
use spawn_core::coord::{DriftAction, DriftCause, RepoPath};
use spawn_core::id::Principal;
use spawn_postgres::{PendingDrift, PostgresStore};

use super::{Escalation, Facts, Order, Why, submit, worker};

/// What the dispatcher does about one task's pending drifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer<'a> {
    /// Ask the supervisor; type nothing.
    Replan(&'a PendingDrift),
    /// Merge main at the next idle prompt.
    Rebase(&'a PendingDrift),
    /// Type one note naming the new bundle.
    Refresh(&'a PendingDrift),
}

/// One answer per task with pending drifts, by task: its latest replan;
/// else its latest rebase not merged yet; else its latest drift when that
/// is a refresh.
pub(super) fn answers(drifts: &[PendingDrift]) -> Vec<Answer<'_>> {
    let mut by_task: BTreeMap<i64, Vec<&PendingDrift>> = BTreeMap::new();
    for drift in drifts {
        by_task.entry(drift.task).or_default().push(drift);
    }
    let mut out = Vec::new();
    for list in by_task.values_mut() {
        list.sort_by_key(|drift| drift.event);
        let latest =
            |pick: &dyn Fn(&PendingDrift) -> bool| list.iter().rev().copied().find(|d| pick(d));
        if let Some(replan) = latest(&|d| matches!(d.action, DriftAction::Replan(_))) {
            out.push(Answer::Replan(replan));
        } else if let Some(rebase) =
            latest(&|d| matches!(d.action, DriftAction::Rebase { .. }) && !d.merged)
        {
            out.push(Answer::Rebase(rebase));
        } else if let Some(last) = list.last()
            && matches!(last.action, DriftAction::RefreshFacts { .. })
        {
            out.push(Answer::Refresh(last));
        }
    }
    out
}

/// What moved, in a few words.
fn cause_line(cause: &DriftCause) -> String {
    match cause {
        DriftCause::MainMoved { from, to, .. } => format!(
            "main moved {}..{}",
            short(from.as_str()),
            short(to.as_str())
        ),
        DriftCause::SiblingTouched { task, commit, .. } => {
            format!("task #{task}'s checkpoint {}", short(commit.as_str()))
        }
    }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The digest items of the replans: one per drifted task, tagged
/// `<session> drift-<task>-<event>`, a condition while the drift is the
/// task's latest replan under its contract.
pub(super) fn escalations(drifts: &[PendingDrift]) -> Vec<Escalation> {
    answers(drifts)
        .into_iter()
        .filter_map(|answer| match answer {
            Answer::Replan(drift) => match &drift.action {
                DriftAction::Replan(replan) => Some(replan_item(drift, replan.conflicts())),
                DriftAction::Rebase { .. } | DriftAction::RefreshFacts { .. } => None,
            },
            Answer::Rebase(_) | Answer::Refresh(_) => None,
        })
        .collect()
}

/// The digest item of `drift`, a replan naming `conflicts`.
fn replan_item(drift: &PendingDrift, conflicts: &BTreeSet<RepoPath>) -> Escalation {
    let shown: Vec<&str> = conflicts.iter().take(5).map(RepoPath::as_str).collect();
    let more = match conflicts.len().saturating_sub(5) {
        0 => String::new(),
        more => format!(" (+{more} more)"),
    };
    Escalation {
        session_id: drift.session_id.clone(),
        id: format!("drift-{}-{}", drift.task, drift.event),
        why: Why::Drift,
        line: format!(
            "task #{task} (mission #{}): {} conflicts with it on {}{more}; nothing more is typed \
             into its worker. Write its next contract revision (`spawn task contract {task} \
             --contract-file <path>`) or cancel it",
            drift.mission,
            cause_line(&drift.cause),
            shown.join(", "),
            task = drift.task,
        ),
        since_ms: None,
    }
}

/// The (task, drift event) rebases this process ran and found nothing to
/// merge (`Merge::Current`): no record ends them, so they are not run
/// again until a restart, which runs each once more.
static CURRENT: Mutex<BTreeSet<(i64, i64)>> = Mutex::new(BTreeSet::new());

/// Act on `drifts` for the workers `rows` describe, under `root` (none: no
/// workspace here, nothing merged nor typed): each rebase merged at its
/// worker's idle prompt, each refresh's note typed there. Log lines in
/// `lines`.
pub(super) fn react(
    store: &Arc<PostgresStore>,
    root: Option<&Path>,
    rows: &[Facts],
    drifts: &[PendingDrift],
    principal: &Principal,
    lines: &mut Vec<String>,
) {
    let Some(root) = root else {
        return;
    };
    for answer in answers(drifts) {
        let (Answer::Rebase(drift) | Answer::Refresh(drift)) = answer else {
            continue;
        };
        let Some(facts) = rows
            .iter()
            .find(|facts| facts.session_id == drift.session_id)
        else {
            continue;
        };
        if !facts.turn_stopped_idle() {
            continue;
        }
        match answer {
            Answer::Rebase(_) => rebase(store, root, drift, lines),
            Answer::Refresh(_) => {
                let key = note_key(drift);
                if facts
                    .sent(&key)
                    .is_some_and(|sent| worker::reached_with(sent.succeeded, sent.error.as_deref()))
                {
                    continue;
                }
                let line = note(store, root, drift).and_then(|text| {
                    let order = Order::to(
                        facts,
                        key.clone(),
                        CommandAction::Input {
                            text,
                            tags: Vec::new(),
                        },
                    );
                    submit(store, principal, order, None)
                        .map(|_sent| format!("dispatch: {key} -> {}", drift.session_id))
                });
                lines.push(line.unwrap_or_else(|error| {
                    format!("dispatch: {key}: {error}; tried again next pass")
                }));
            }
            Answer::Replan(_) => {}
        }
    }
}

/// The key of the note answering a refresh.
pub(super) fn note_key(drift: &PendingDrift) -> String {
    format!("drift-note-{}-{}", drift.task, drift.event)
}

/// Merge main into the drifted worker's workspace.
fn rebase(store: &Arc<PostgresStore>, root: &Path, drift: &PendingDrift, lines: &mut Vec<String>) {
    let done = (drift.task, drift.event);
    if CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&done)
    {
        return;
    }
    let merge = crate::main_merge::merge_main(store, root, &drift.agent_id, &drift.session_id);
    match merge {
        crate::main_merge::Merge::Busy(_) => {}
        crate::main_merge::Merge::Current | crate::main_merge::Merge::NotMounted => {
            CURRENT
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(done);
        }
        other => lines.push(format!(
            "dispatch: task #{} drift (event {}): main into its workspace: {other:?}",
            drift.task, drift.event
        )),
    }
}

/// The note of a refresh: it names the stale digests as citations from the
/// bundle the worker was delivered earlier, and the replacement bundle
/// folded again and kept, by digest.
fn note(store: &PostgresStore, root: &Path, drift: &PendingDrift) -> Result<String, String> {
    let DriftAction::RefreshFacts { stale } = &drift.action else {
        return Err("not a refresh".to_string());
    };
    let held = store
        .task_contract_held(drift.task)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("task #{} has no contract", drift.task))?;
    let folded = crate::coord_store::bundle::fold(
        store,
        drift.mission,
        drift.task,
        held.contract.invariants.clone(),
    )?;
    let cas = crate::deliver::context_store(root)?;
    let kept = crate::coord_store::bundle::keep(&cas, &folded)?;
    cas.pin_task(drift.task, &kept)?;
    let bundle = kept[0];
    let shown: Vec<String> = stale.iter().take(3).map(ToString::to_string).collect();
    let left_out = if folded.omitted.any() {
        format!(
            " It names {} of the mission's facts (open tasks' and the newest first); {}.",
            folded.facts.len(),
            folded.omitted.line()
        )
    } else {
        String::new()
    };
    Ok(format!(
        "Spawn: {} changed the file(s) cited by the {} stale fact(s) in the context bundle \
         your worker was delivered earlier (stale fact digest(s): {}{}). The replacement \
         context bundle is {bundle} (`spawn context show {bundle}`), folded again from the \
         mission as it stands now and kept in the context store: re-read those changed files \
         and check the cited facts again before you rely on them.{left_out} Your contract and \
         leases are unchanged.",
        cause_line(&drift.cause),
        stale.len(),
        shown.join(", "),
        if stale.len() > 3 { ", …" } else { "" }
    ))
}

#[cfg(test)]
mod tests;
