//! Contracted task checkpoint lease extension and sibling drift judgement ([`checkpoints`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use spawn_core::coord::{
    DriftAction, DriftCause, FileLockLease, RepoPath, TaskContract, classify, extension,
};
use spawn_core::id::CommitId;
use spawn_postgres::{DriftTarget, PendingDrift, PostgresStore};

use super::landing::record;
use super::{Measured, open_d6};
use crate::coord_store::cas::ContextCas;

static JUDGED: Mutex<BTreeSet<(i64, i64)>> = Mutex::new(BTreeSet::new());

#[derive(Debug, Default)]
pub(crate) struct Judged {
    pub(crate) lines: Vec<String>,
    pub(crate) extended: bool,
}

impl Judged {
    fn said(line: String) -> Self {
        Self {
            lines: vec![line],
            extended: false,
        }
    }
}

pub(super) fn replans_asked(pending: &[PendingDrift]) -> BTreeSet<(i64, i64)> {
    pending
        .iter()
        .filter_map(|d| match (&d.cause, &d.action) {
            (DriftCause::SiblingTouched { task, .. }, DriftAction::Replan(_)) => {
                Some((d.task, *task))
            }
            _ => None,
        })
        .collect()
}

pub(super) fn to_record(
    asked: &mut BTreeSet<(i64, i64)>,
    holder: i64,
    sibling: i64,
    action: &DriftAction,
) -> bool {
    !matches!(action, DriftAction::Replan(_)) || asked.insert((holder, sibling))
}

pub(crate) fn checkpoints(store: &PostgresStore) -> Judged {
    let targets = match store.drift_targets(None, None) {
        Ok(t) => t,
        Err(e) => return Judged::said(format!("drift: the contracted tasks: {e}")),
    };
    let fresh: Vec<&DriftTarget> = {
        let judged = JUDGED.lock().unwrap_or_else(PoisonError::into_inner);
        targets
            .iter()
            .filter(|t| t.head_event.is_some_and(|e| !judged.contains(&(t.task, e))))
            .collect()
    };
    if fresh.is_empty() {
        return Judged::default();
    }
    let cas = match open_d6() {
        Ok(c) => c,
        Err(e) => return Judged::said(format!("drift: checkpoints not judged: {e}")),
    };
    let mut all = Judged::default();
    let mut asked = match store.pending_drifts() {
        Ok(p) => replans_asked(&p),
        Err(e) => {
            all.lines.push(format!(
                "drift: the pending drifts: {e}; a replan already asked may be asked again"
            ));
            BTreeSet::new()
        }
    };
    for target in fresh {
        let event = target.head_event.unwrap_or_default();
        match judge(store, &cas, target, event, &mut asked) {
            Ok(judged) => {
                all.lines.extend(judged.lines);
                all.extended |= judged.extended;
                JUDGED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert((target.task, event));
            }
            Err(e) => all.lines.push(format!(
                "drift: task #{}'s checkpoint (event {event}): {e}; judged again next pass",
                target.task
            )),
        }
    }
    all
}

fn judge(
    store: &PostgresStore,
    cas: &spawn_host::CasMerkleStore,
    target: &DriftTarget,
    event: i64,
    asked: &mut BTreeSet<(i64, i64)>,
) -> Result<Judged, String> {
    let Some(measured) = Measured::of(cas, store, target)? else {
        return Ok(Judged::default());
    };
    let touched = measured.touched()?;
    let contract = &target.held.contract;
    let holders = store
        .lease_holders(contract.source.as_str(), target.task)
        .map_err(|e| e.to_string())?;
    let found = extension(&touched, &contract.leases, &holders);
    let mut judged = Judged::default();
    if let Some(leases) = found.extended(&contract.leases) {
        let line = match extend(store, contract, leases) {
            Ok(line) => {
                judged.extended = true;
                line
            }
            Err(e) => format!("drift: task #{}: {e}", target.task),
        };
        judged.lines.push(line);
    }
    let commit =
        CommitId::new(target.head.clone().unwrap_or_default()).map_err(|e| e.to_string())?;
    for (holder, paths) in &found.blocked {
        let touch = Touch {
            sibling: target.task,
            commit: &commit,
            event,
        };
        let line = drift_holder(store, *holder, paths, &touch, asked).unwrap_or_else(|e| {
            format!(
                "drift: task #{holder} under task #{}'s checkpoint: {e}; no drift recorded",
                target.task
            )
        });
        judged.lines.push(line);
    }
    Ok(judged)
}

fn extend(
    store: &PostgresStore,
    contract: &TaskContract,
    leases: BTreeSet<FileLockLease>,
) -> Result<String, String> {
    let added = leases.len() - contract.leases.len();
    let next = TaskContract {
        revision: contract
            .revision
            .checked_add(1)
            .ok_or("no revision follows the last")?,
        leases,
        ..contract.clone()
    };
    let event = store
        .task_contract(&next)
        .map_err(|e| format!("extend its contract: {e}"))?;
    let kept = ContextCas::locate(None)
        .and_then(|dir| ContextCas::open(&dir))
        .and_then(|cas| cas.pin_task(next.task, &[cas.put(&next)?]));
    Ok(match kept {
        Ok(()) => format!(
            "drift: task #{} contract extended to revision {} with {added} shared lease(s) it \
             touched (event {event})",
            next.task, next.revision
        ),
        Err(e) => format!(
            "drift: task #{} contract extended to revision {} (event {event}); not in the \
             context store: {e}",
            next.task, next.revision
        ),
    })
}

struct Touch<'a> {
    sibling: i64,
    commit: &'a CommitId,
    event: i64,
}

fn drift_holder(
    store: &PostgresStore,
    holder: i64,
    paths: &BTreeSet<RepoPath>,
    touch: &Touch<'_>,
    asked: &mut BTreeSet<(i64, i64)>,
) -> Result<String, String> {
    let sibling = touch.sibling;
    let held = store
        .task_contract_held(holder)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("task #{holder} holds leases but no contract"))?;
    let Some(action) = classify(
        paths,
        &held.contract.leases,
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    ) else {
        return Ok(format!(
            "drift: task #{holder}'s leases no longer hold what task #{sibling} touched"
        ));
    };
    if !to_record(asked, holder, sibling, &action) {
        return Ok(format!(
            "drift: task #{holder} already has a replan pending for task #{sibling}'s changes; \
             not drifted again (event {})",
            touch.event
        ));
    }
    let target = DriftTarget {
        task: holder,
        mission: held.contract.mission,
        session_id: String::new(),
        head: None,
        head_event: None,
        held,
    };
    let cause = DriftCause::SiblingTouched {
        task: sibling,
        commit: touch.commit.clone(),
        event: touch.event,
    };
    record(store, &target, cause, action)
}
