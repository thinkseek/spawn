//! Dispatcher reaction to `task.drifted`: replan escalations, idle rebases, and refresh notes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use spawn_core::command::CommandAction;
use spawn_core::coord::{DriftAction, DriftCause, RepoPath};
use spawn_core::id::Principal;
use spawn_postgres::{PendingDrift, PostgresStore};

use super::{Escalation, Facts, Order, Sent, Why, submit, worker};

const NOTE_RETRIES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Answer<'a> {
    Replan(&'a PendingDrift),
    Rebase(&'a PendingDrift),
    Refresh(&'a PendingDrift),
}

pub(super) fn answers(drifts: &[PendingDrift]) -> Vec<Answer<'_>> {
    let mut by_task: BTreeMap<i64, Vec<&PendingDrift>> = BTreeMap::new();
    for drift in drifts {
        by_task.entry(drift.task).or_default().push(drift);
    }
    let mut out = Vec::new();
    for list in by_task.values_mut() {
        list.sort_by_key(|d| d.event);
        let latest =
            |pick: &dyn Fn(&PendingDrift) -> bool| list.iter().rev().copied().find(|d| pick(d));
        if let Some(d) = latest(&|d| matches!(d.action, DriftAction::Replan(_))) {
            out.push(Answer::Replan(d));
        } else if let Some(d) =
            latest(&|d| matches!(d.action, DriftAction::Rebase { .. }) && !d.merged)
        {
            out.push(Answer::Rebase(d));
        } else if let Some(last) = list.last()
            && matches!(last.action, DriftAction::RefreshFacts { .. })
        {
            out.push(Answer::Refresh(last));
        }
    }
    out
}

fn cause_line(cause: &DriftCause) -> String {
    fn short(s: &str) -> &str {
        s.get(..12).unwrap_or(s)
    }
    match cause {
        DriftCause::MainMoved { from, to, .. } => {
            format!(
                "main moved {}..{}",
                short(from.as_str()),
                short(to.as_str())
            )
        }
        DriftCause::SiblingTouched { task, commit, .. } => {
            format!("task #{task}'s checkpoint {}", short(commit.as_str()))
        }
    }
}

pub(super) fn escalations(drifts: &[PendingDrift]) -> Vec<Escalation> {
    answers(drifts)
        .into_iter()
        .filter_map(|answer| match answer {
            Answer::Replan(drift) => match &drift.action {
                DriftAction::Replan(r) => Some(replan_item(drift, r.conflicts())),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn replan_item(drift: &PendingDrift, conflicts: &BTreeSet<RepoPath>) -> Escalation {
    let shown: Vec<&str> = conflicts.iter().take(5).map(RepoPath::as_str).collect();
    let more = match conflicts.len().saturating_sub(5) {
        0 => String::new(),
        n => format!(" (+{n} more)"),
    };
    Escalation::new(
        drift.session_id.clone(),
        format!("drift-{}-{}", drift.task, drift.event),
        Why::Drift,
        format!(
            "task #{task} (mission #{}): {} conflicts with it on {}{more}; nothing more is typed \
             into its worker. Write its next contract revision (`spawn task contract {task} \
             --contract-file <path>`) or cancel it",
            drift.mission,
            cause_line(&drift.cause),
            shown.join(", "),
            task = drift.task,
        ),
        None,
    )
}

static CURRENT: Mutex<BTreeSet<(i64, i64)>> = Mutex::new(BTreeSet::new());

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
            .find(|f| f.session_id == drift.session_id && f.turn_stopped_idle())
        else {
            continue;
        };
        match answer {
            Answer::Rebase(_) => rebase(store, root, drift, lines),
            Answer::Refresh(_) => {
                let key = note_key(drift);
                let outbound = match note_plan(&key, &facts.dispatched, super::now_ms()) {
                    NotePlan::Done | NotePlan::Wait => continue,
                    NotePlan::Exhausted { attempts, last } => {
                        lines.push(format!(
                            "dispatch: {key}: refresh note not delivered after {attempts} attempts \
                             ({:?}); not retried again",
                            last.error.as_deref().unwrap_or("no error")
                        ));
                        continue;
                    }
                    NotePlan::Send(next) => next,
                };
                let line = note(store, root, drift).and_then(|text| {
                    let order = Order::to(
                        facts,
                        outbound.clone(),
                        CommandAction::Input {
                            text,
                            tags: Vec::new(),
                        },
                    );
                    submit(store, principal, order, None)
                        .map(|submitted| note_line(&outbound, &drift.session_id, submitted))
                });
                lines.push(line.unwrap_or_else(|e| {
                    format!("dispatch: {outbound}: {e}; tried again next pass")
                }));
            }
            Answer::Replan(_) => {}
        }
    }
}

pub(super) fn note_key(drift: &PendingDrift) -> String {
    format!("drift-note-{}-{}", drift.task, drift.event)
}

#[derive(Debug, PartialEq)]
pub(super) enum NotePlan<'a> {
    Done,
    Wait,
    Send(String),
    Exhausted { attempts: usize, last: &'a Sent },
}

pub(super) fn note_plan<'a>(key: &str, dispatched: &'a [Sent], now_ms: i64) -> NotePlan<'a> {
    let retry = format!("{key}-retry-");
    let attempts: Vec<&'a Sent> = dispatched
        .iter()
        .filter(|s| s.key == key || s.key.starts_with(&retry))
        .collect();
    if attempts
        .iter()
        .any(|s| worker::reached_with(s.succeeded, s.error.as_deref()))
    {
        return NotePlan::Done;
    }
    let Some(last) = attempts.last().copied() else {
        return NotePlan::Send(key.to_string());
    };
    let finished = last.finished_at_ms.unwrap_or(last.created_at_ms);
    if now_ms < finished.saturating_add(crate::deliver::retry_wait_ms(attempts.len())) {
        return NotePlan::Wait;
    }
    if attempts.len() > NOTE_RETRIES {
        return NotePlan::Exhausted {
            attempts: attempts.len(),
            last,
        };
    }
    NotePlan::Send(format!("{retry}{}", attempts.len()))
}

fn note_line(key: &str, session_id: &str, submitted: bool) -> String {
    if submitted {
        format!("dispatch: {key} -> {session_id}")
    } else {
        format!("dispatch: {key}: not submitted (command already recorded or session busy)")
    }
}

fn rebase(store: &Arc<PostgresStore>, root: &Path, drift: &PendingDrift, lines: &mut Vec<String>) {
    let done = (drift.task, drift.event);
    if CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&done)
    {
        return;
    }
    match crate::main_merge::merge_main(store, root, &drift.agent_id, &drift.session_id) {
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

fn note(store: &PostgresStore, root: &Path, drift: &PendingDrift) -> Result<String, String> {
    let DriftAction::RefreshFacts { stale } = &drift.action else {
        return Err("not a refresh".to_string());
    };
    let held = store
        .task_contract_held(drift.task)
        .map_err(|e| e.to_string())?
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
        "Spawn: {} changed the file(s) cited by the {} stale fact(s) in the context bundle your \
         worker was delivered earlier (stale fact digest(s): {}{}). The replacement context \
         bundle is {bundle} (`spawn context show {bundle}`), folded again from the mission as it \
         stands now and kept in the context store: re-read those changed files and check the \
         cited facts again before you rely on them.{left_out} Your contract and leases are \
         unchanged.",
        cause_line(&drift.cause),
        stale.len(),
        shown.join(", "),
        if stale.len() > 3 { ", …" } else { "" }
    ))
}

#[cfg(test)]
mod tests;
