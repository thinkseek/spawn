//! Drift judgement when `main` moves ([`main_moved`]).

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::control::TaskDriftedRecord;
use spawn_core::coord::{DriftAction, DriftCause, RepoPath, classify};
use spawn_core::id::CommitId;
use spawn_host::CasMerkleStore;
use spawn_postgres::{DriftTarget, PostgresStore};

use super::{Measured, cited_by, may_conflict, open_d6};
use crate::deliver::D6Tree;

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
        .map_err(|e| e.to_string())?;
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let cas = open_d6()?;
    let main_from = D6Tree::of_commit(&cas, store, from)?;
    let main_to = D6Tree::of_commit(&cas, store, to)?;
    let delta = main_from.touched(&main_to)?;
    let cause = DriftCause::MainMoved {
        from: CommitId::new(from).map_err(|e| e.to_string())?,
        to: CommitId::new(to).map_err(|e| e.to_string())?,
        event,
    };
    let mut lines = Vec::new();
    for target in &targets {
        let judged = action(store, &cas, target, &delta, &main_to).and_then(|act| {
            act.map_or(Ok(None), |act| {
                record(store, target, cause.clone(), act).map(Some)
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

pub(super) fn record(
    store: &PostgresStore,
    target: &DriftTarget,
    cause: DriftCause,
    action: DriftAction,
) -> Result<String, String> {
    let word = word(&action);
    let event = store
        .task_drifted(&TaskDriftedRecord {
            id: target.task,
            contract: target.held.digest,
            cause,
            action,
            extra: BTreeMap::new(),
        })
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "drift: task #{} {word} (task.drifted event {event})",
        target.task
    ))
}

pub(super) const fn word(action: &DriftAction) -> &'static str {
    match action {
        DriftAction::RefreshFacts { .. } => "refresh_facts",
        DriftAction::Rebase { .. } => "rebase",
        DriftAction::Replan(_) => "replan",
    }
}
