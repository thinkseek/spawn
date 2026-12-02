//! Drift when main moves ([`main_moved`]): the integrator's hook after a
//! recorded `task.landed` and after the owner's `source.moved`, inside the
//! landing hold.
//!
//! For each open contracted task on the source (but the one that landed):
//! the paths main changed (`Δmain`, a Merkle diff of `from` and `to`), the
//! paths the task changed from its effective base, the files the facts of
//! its bundle cite (`cited_by`) and, only where `Δmain` meets what it
//! touched, the write-free merge probe of (effective base, `to`, head);
//! then `coord::classify`. No overlap records nothing; otherwise one
//! `task.drifted` keyed `drift-<task>-main-<to>`. Nothing here ever fails
//! or delays the landing: what goes wrong is said, and no drift is
//! recorded for it.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::control::TaskDriftedRecord;
use spawn_core::coord::{DriftAction, DriftCause, RepoPath, classify};
use spawn_core::id::CommitId;
use spawn_host::CasMerkleStore;
use spawn_postgres::{DriftTarget, PostgresStore};

use super::{Measured, cited_by, may_conflict, open_d6};
use crate::deliver::D6Tree;

/// Judge the move of `source`'s main from `from` to `to`, recorded as
/// event `event`, for every open contracted task there but `except`, and
/// record each drift. Returns log lines; never an error.
pub(crate) fn main_moved(
    store: &PostgresStore,
    source: &str,
    (from, to): (&str, &str),
    event: i64,
    except: Option<i64>,
) -> Vec<String> {
    if from == to {
        return Vec::new();
    }
    judge(store, source, (from, to), event, except).unwrap_or_else(|error| {
        vec![format!(
            "drift: main of {source} {from}..{to} (event {event}) not judged: {error}; no drift \
             recorded"
        )]
    })
}

fn judge(
    store: &PostgresStore,
    source: &str,
    (from, to): (&str, &str),
    event: i64,
    except: Option<i64>,
) -> Result<Vec<String>, String> {
    let targets = store
        .drift_targets(Some(source), except)
        .map_err(|error| error.to_string())?;
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let cas = open_d6()?;
    let main_from = D6Tree::of_commit(&cas, store, from)?;
    let main_to = D6Tree::of_commit(&cas, store, to)?;
    let delta = main_from.touched(&main_to)?;
    let cause = DriftCause::MainMoved {
        from: CommitId::new(from).map_err(|error| error.to_string())?,
        to: CommitId::new(to).map_err(|error| error.to_string())?,
        event,
    };
    let mut lines = Vec::new();
    for target in &targets {
        let judged = action(store, &cas, target, &delta, &main_to).and_then(|action| {
            action.map_or(Ok(None), |action| {
                record(store, target, cause.clone(), action).map(Some)
            })
        });
        match judged {
            Ok(Some(line)) => lines.push(line),
            Ok(None) => {}
            Err(error) => lines.push(format!(
                "drift: task #{} under main {to} (event {event}): {error}; no drift recorded",
                target.task
            )),
        }
    }
    Ok(lines)
}

/// What the move `delta` (main now at `main_to`) asks of `target`: its
/// cited facts are those of the bundle its worker was delivered
/// ([`cited_by`]), judged from the same context store as the trees, with a
/// fresh fold as the fallback when that delivered bundle is gone.
pub(super) fn action(
    store: &PostgresStore,
    cas: &CasMerkleStore,
    target: &DriftTarget,
    delta: &BTreeSet<RepoPath>,
    main_to: &D6Tree<'_>,
) -> Result<Option<DriftAction>, String> {
    let (touched, conflicts) = match Measured::of(cas, store, target)? {
        Some(measured) => {
            let touched = measured.touched()?;
            let conflicts = if may_conflict(delta, &touched) {
                measured.conflicts(cas, main_to)?
            } else {
                BTreeSet::new()
            };
            (touched, conflicts)
        }
        None => (BTreeSet::new(), BTreeSet::new()),
    };
    Ok(classify(
        delta,
        &target.held.contract.leases,
        &touched,
        &cited_by(store, cas, target)?,
        &conflicts,
    ))
}

/// Record `action` for `target`, caused by `cause`; the log line.
pub(super) fn record(
    store: &PostgresStore,
    target: &DriftTarget,
    cause: DriftCause,
    action: DriftAction,
) -> Result<String, String> {
    let word = word(&action);
    let drift = TaskDriftedRecord {
        id: target.task,
        contract: target.held.digest,
        cause,
        action,
        extra: BTreeMap::new(),
    };
    let event = store
        .task_drifted(&drift)
        .map_err(|error| error.to_string())?;
    Ok(format!(
        "drift: task #{} {word} (task.drifted event {event})",
        target.task
    ))
}

/// A drift action's wire word.
pub(super) const fn word(action: &DriftAction) -> &'static str {
    match action {
        DriftAction::RefreshFacts { .. } => "refresh_facts",
        DriftAction::Rebase { .. } => "rebase",
        DriftAction::Replan(_) => "replan",
    }
}
