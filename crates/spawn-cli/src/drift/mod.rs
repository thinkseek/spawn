//! Drift: what a move under an open contracted task means for it, decided
//! when the move happens rather than at the task's gate
//! (`spawn_core::coord::DriftRecord`, `task.drifted`).
//!
//! Two moves are judged here:
//! - **main moved** ([`main_moved`]): the integrator, inside the landing
//!   hold, right after it recorded `task.landed` or the owner's
//!   `source.moved`, so the `to` it names always matches a recorded move;
//!   an integrator stopped between its push and that record writes no
//!   drift (docs/design.md §14, and `spawn_task_drifted` refuses a drift
//!   naming no recorded move). One stopped after the record and before
//!   this judgement leaves that move unjudged: nothing replays a recorded
//!   move, so its open tasks meet it at their gates, as they did before
//!   drift was judged at all;
//! - **a sibling checkpointed** ([`checkpoints`]): the dispatcher, at each
//!   new `artifact.committed` of a contracted task, extends the task's
//!   contract with the paths it touched outside its leases, or drifts the
//!   task that holds them exclusively.
//!
//! Every judgement reads D6 and writes nothing there: the task's touched
//! paths by Merkle diff from its effective base ([`Measured`]), and its
//! conflicts with main by the write-free probe (`predict_conflicts`, never
//! `merge_trees`). The verdict is the pure `coord::classify`; the record is
//! keyed `drift-<task>-main-<to>` or `drift-<task>-sib-<event>`, so the
//! same move judged twice (a retried landing or owner move, a restarted
//! dispatcher judging a checkpoint again) writes nothing new.

mod landing;
mod sibling;

#[cfg(test)]
mod tests;

pub(crate) use landing::main_moved;
pub(crate) use sibling::checkpoints;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{RepoPath, Sha256, cited};
use spawn_host::{CasMerkleStore, MergeOptions, predict_conflicts};
use spawn_postgres::{DriftTarget, PostgresStore, TaskMerge};

use crate::deliver::D6Tree;

/// The D6 store of this host (`SPAWN_D6_CAS_DIR`, or
/// `<SPAWN_WORKSPACE_ROOT>/.d6/cas`).
pub(crate) fn open_d6() -> Result<CasMerkleStore, String> {
    let dir = crate::coord_cli::cas::ContextCas::locate(None)?;
    CasMerkleStore::open(&dir)
        .map_err(|error| format!("open the D6 store at {}: {error}", dir.display()))
}

/// Where an open task's changes are measured from, and its head.
pub(crate) struct Measured<'a> {
    /// Its effective base: the contract's base, or the main its latest
    /// `base_merged` merge since that base took in.
    pub(crate) base: D6Tree<'a>,
    /// The tree of its session's latest checkpoint.
    pub(crate) head: D6Tree<'a>,
}

impl<'a> Measured<'a> {
    /// `target`'s trees, read from `cas`; none when its session has no
    /// checkpoint yet, or its latest is none of the task's (its changes are
    /// then nothing: the head is the base).
    pub(crate) fn of(
        cas: &'a CasMerkleStore,
        store: &PostgresStore,
        target: &DriftTarget,
    ) -> Result<Option<Self>, String> {
        let Some(head) = target.head.as_deref() else {
            return Ok(None);
        };
        let base = match store
            .task_merge(target.task, head)
            .map_err(|error| error.to_string())?
        {
            TaskMerge::UnknownCheckpoint => return Ok(None),
            TaskMerge::Unmerged => {
                D6Tree::of_commit(cas, store, target.held.contract.base.commit.as_str())?
            }
            TaskMerge::Merged(merge) => D6Tree::merged_main(cas, store, &merge)?,
        };
        let head = D6Tree::of_commit(cas, store, head)?;
        Ok(Some(Self { base, head }))
    }

    /// The paths the task changed from its effective base.
    pub(crate) fn touched(&self) -> Result<BTreeSet<RepoPath>, String> {
        self.base.touched(&self.head)
    }

    /// The paths a three-way merge of (effective base, `main`, head) would
    /// report conflicting, found without writing to the store.
    pub(crate) fn conflicts(
        &self,
        cas: &CasMerkleStore,
        main: &D6Tree<'_>,
    ) -> Result<BTreeSet<RepoPath>, String> {
        predict_conflicts(
            cas,
            self.base.root(),
            main.root(),
            self.head.root(),
            &MergeOptions::default(),
        )
        .map_err(|error| format!("probe the merge: {error}"))?
        .into_iter()
        .map(|conflict| {
            let text = conflict
                .path
                .as_str()
                .ok_or_else(|| format!("the conflict at {} is not UTF-8", conflict.path.shown()))?;
            RepoPath::new(text).map_err(|error| format!("the conflict at {text}: {error}"))
        })
        .collect()
    }
}

/// The facts each mission's bundle names that cite a file (the same
/// bounded fold a bundle takes, `coord_cli::bundle::bounded_facts`), folded
/// once per mission per judgement.
#[derive(Default)]
pub(crate) struct Cited(BTreeMap<i64, BTreeMap<Sha256, RepoPath>>);

impl Cited {
    /// The cited files of mission `mission`'s facts.
    pub(crate) fn of(
        &mut self,
        store: &PostgresStore,
        mission: i64,
    ) -> Result<&BTreeMap<Sha256, RepoPath>, String> {
        match self.0.entry(mission) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let handoffs = store
                    .mission_handoffs(mission)
                    .map_err(|error| error.to_string())?;
                let (ranked, _) = crate::coord_cli::bundle::bounded_facts(&handoffs)?;
                Ok(entry.insert(cited(&ranked.into_iter().collect())))
            }
        }
    }
}

/// Whether some path of `delta` nests with one of `touched`: only then can
/// a merge probe find a conflict that matters (an untouched path has head
/// equal to base, and merges cleanly).
pub(crate) fn may_conflict(delta: &BTreeSet<RepoPath>, touched: &BTreeSet<RepoPath>) -> bool {
    delta
        .iter()
        .any(|path| touched.iter().any(|other| other.nests_with(path)))
}
