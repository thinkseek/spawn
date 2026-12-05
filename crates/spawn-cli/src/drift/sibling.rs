//! A contracted task's checkpoint and its leases ([`checkpoints`]): the
//! dispatcher's hook at each new `artifact.committed` of an open
//! contracted task.
//!
//! The paths the checkpoint changed from the task's effective base that no
//! lease of its own covers either extend its contract
//! (`coord::extension`: a shared file lease each, revision + 1, written
//! through `spawn_task_contract` under `contract-<task>-<rev>`), or, where
//! another open task holds them exclusively, drift that holder
//! (`SiblingTouched`, `coord::classify` over its leases: an exclusive hit
//! is a replan), keyed `drift-<holder>-sib-<event>`.
//!
//! A checkpoint is judged once per process ([`JUDGED`]); a restarted
//! dispatcher judges each latest checkpoint again and writes nothing new:
//! an extension already written leaves nothing uncovered, and a drift's
//! key is its record.
//!
//! A holder already asked about by a pending `SiblingTouched` replan
//! from the same sibling task ([`replans_asked`]) is not drifted again by
//! that sibling's later checkpoints ([`to_record`]): the overlap stands
//! until the supervisor answers the replan, and a new key per checkpoint
//! would only read as news.
//!
//! A pass that wrote an extension says so ([`Judged::extended`]): the
//! dispatcher then writes the worker's `.spawn/context/contract.json`
//! again in the same pass, so a handoff sealed after it names the revision
//! the worker now works under.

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

/// The checkpoints this process judged, as (task, `artifact.committed`
/// event).
static JUDGED: Mutex<BTreeSet<(i64, i64)>> = Mutex::new(BTreeSet::new());

/// What judging checkpoints did: its log lines, and whether it wrote some
/// contract's next revision.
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

/// The (holder, sibling task) pairs a pending replan already asks about:
/// each `SiblingTouched` drift with a replan, by the task it drifted and
/// the sibling whose checkpoint caused it.
pub(super) fn replans_asked(pending: &[PendingDrift]) -> BTreeSet<(i64, i64)> {
    pending
        .iter()
        .filter_map(|drift| match (&drift.cause, &drift.action) {
            (DriftCause::SiblingTouched { task, .. }, DriftAction::Replan(_)) => {
                Some((drift.task, *task))
            }
            _ => None,
        })
        .collect()
}

/// Whether `action`, for `holder` under a checkpoint of `sibling`, is to
/// be recorded: anything but a replan `asked` already holds. A replan to
/// record joins `asked`, so the same pass asks it once too.
pub(super) fn to_record(
    asked: &mut BTreeSet<(i64, i64)>,
    holder: i64,
    sibling: i64,
    action: &DriftAction,
) -> bool {
    !matches!(action, DriftAction::Replan(_)) || asked.insert((holder, sibling))
}

/// Judge the latest checkpoint of every open contracted task not judged
/// yet in this process; never an error.
pub(crate) fn checkpoints(store: &PostgresStore) -> Judged {
    let targets = match store.drift_targets(None, None) {
        Ok(targets) => targets,
        Err(error) => return Judged::said(format!("drift: the contracted tasks: {error}")),
    };
    let fresh: Vec<&DriftTarget> = {
        let judged = JUDGED.lock().unwrap_or_else(PoisonError::into_inner);
        targets
            .iter()
            .filter(|target| {
                target
                    .head_event
                    .is_some_and(|event| !judged.contains(&(target.task, event)))
            })
            .collect()
    };
    if fresh.is_empty() {
        return Judged::default();
    }
    let cas = match open_d6() {
        Ok(cas) => cas,
        Err(error) => return Judged::said(format!("drift: checkpoints not judged: {error}")),
    };
    let mut all = Judged::default();
    let mut asked = match store.pending_drifts() {
        Ok(pending) => replans_asked(&pending),
        Err(error) => {
            all.lines.push(format!(
                "drift: the pending drifts: {error}; a replan already asked may be asked again"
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
            Err(error) => all.lines.push(format!(
                "drift: task #{}'s checkpoint (event {event}): {error}; judged again next pass",
                target.task
            )),
        }
    }
    all
}

/// Judge `target`'s checkpoint, event `event`.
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
        .map_err(|error| error.to_string())?;
    let found = extension(&touched, &contract.leases, &holders);
    let mut judged = Judged::default();
    // A refused extension (a report waits for its gate under the contract
    // it was sealed under; the supervisor wrote the revision first) is this
    // checkpoint's outcome: said once, not tried again every pass.
    if let Some(leases) = found.extended(&contract.leases) {
        let line = match extend(store, contract, leases) {
            Ok(line) => {
                judged.extended = true;
                line
            }
            Err(error) => format!("drift: task #{}: {error}", target.task),
        };
        judged.lines.push(line);
    }
    let commit = CommitId::new(target.head.clone().unwrap_or_default())
        .map_err(|error| error.to_string())?;
    for (holder, paths) in &found.blocked {
        let touch = Touch {
            sibling: target.task,
            commit: &commit,
            event,
        };
        let line = drift_holder(store, *holder, paths, &touch, asked).unwrap_or_else(|error| {
            format!(
                "drift: task #{holder} under task #{}'s checkpoint: {error}; no drift recorded",
                target.task
            )
        });
        judged.lines.push(line);
    }
    Ok(judged)
}

/// Write `contract`'s next revision with `leases`, everything else kept,
/// and keep its bytes in the context store for its worker; the log line.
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
        .map_err(|error| format!("extend its contract: {error}"))?;
    // The log holds the revision; the context store is for distribution,
    // and the dispatcher writes the worker's files from it this pass.
    let kept = ContextCas::locate(None)
        .and_then(|dir| ContextCas::open(&dir))
        .and_then(|cas| {
            let digest = cas.put(&next)?;
            cas.pin_task(next.task, &[digest])
        });
    Ok(match kept {
        Ok(()) => format!(
            "drift: task #{} contract extended to revision {} with {added} shared lease(s) it \
             touched (event {event})",
            next.task, next.revision
        ),
        Err(error) => format!(
            "drift: task #{} contract extended to revision {} (event {event}); not in the \
             context store: {error}",
            next.task, next.revision
        ),
    })
}

/// A sibling task's checkpoint: its commit and `artifact.committed` event.
struct Touch<'a> {
    sibling: i64,
    commit: &'a CommitId,
    event: i64,
}

/// Drift `holder`, which holds `paths` exclusively, under the checkpoint
/// `touch`, unless a pending replan already asks about that sibling
/// ([`to_record`]); the log line.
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
        .map_err(|error| error.to_string())?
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
