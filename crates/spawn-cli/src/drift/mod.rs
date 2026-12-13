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

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{Canonical, ContextBundle, Fact, RepoPath, Sha256, cited};
use spawn_host::{CasMerkleStore, MergeOptions, predict_conflicts};
use spawn_postgres::{DriftTarget, PostgresStore, TaskMerge};

use crate::deliver::D6Tree;

/// The D6 store of this host (`SPAWN_D6_CAS_DIR`, or
/// `<SPAWN_WORKSPACE_ROOT>/.d6/cas`).
pub(crate) fn open_d6() -> Result<CasMerkleStore, String> {
    let dir = crate::coord_store::cas::ContextCas::locate(None)?;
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
        let mut paths = self.base.touched(&self.head)?;
        paths.retain(|path| path.as_str() != spawn_core::coord::handoff::HANDOFF_PATH);
        Ok(paths)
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

/// The files the facts of `target`'s **delivered** context bundle cite.
///
/// The worker was given the bundle named by its contract
/// (`target.held.contract.context.bundle`), kept in the same D6 context
/// store the landing judgement reads its trees from. When that bundle and
/// every fact digest it names still load and decode through the store's
/// verified read, the drift is judged against exactly the facts the worker
/// had: a later fold whose record cap cuts the lists differently (sibling
/// leases filling the room after the bundle was delivered) must not rewrite
/// what the worker was told. Only when the delivered bundle or one of its
/// facts is missing from the context store (an evicted D6 record, or a
/// synthetic legacy contract whose bundle was never kept) do we fall back
/// to folding the bundle the mission makes now under the contract's
/// invariants — the same fold the refresh note names its replacement by.
pub(crate) fn cited_by(
    store: &PostgresStore,
    cas: &CasMerkleStore,
    target: &DriftTarget,
) -> Result<BTreeMap<Sha256, RepoPath>, String> {
    match delivered_cited(cas, target)? {
        DeliveredBundle::Complete(cited) => Ok(cited),
        DeliveredBundle::Incomplete { .. } => {
            // The delivered record set is not whole: the missing digests are
            // recorded on the outcome, and every present fact was already
            // decoded and digest-checked by the scan above, so corruption in
            // a later named fact surfaces as an error instead of being masked
            // by an earlier miss (issue #446). Fall back to the fold the
            // mission makes now.
            let folded = crate::coord_store::bundle::fold(
                store,
                target.mission,
                target.task,
                target.held.contract.invariants.clone(),
            )?;
            Ok(cited(&folded.facts))
        }
    }
}

/// The verified read of the bundle the worker was actually delivered.
enum DeliveredBundle {
    /// The bundle and every fact it names loaded, decoded and matched their
    /// canonical digests; the citations classify against exactly the facts
    /// the worker had.
    Complete(BTreeMap<Sha256, RepoPath>),
    /// The delivered bundle record itself is absent (`missing` is empty) or
    /// one or more named fact records are absent (their digests recorded).
    /// Every *present* fact was still verified before this outcome, so a
    /// corrupt or digest-inconsistent later record is an error, never a
    /// silent fallback.
    Incomplete {
        /// Digests of the bundle's named facts the context store did not
        /// hold. The production fallback only needs the incomplete outcome;
        /// the drift regression tests assert the recorded set (issue #446).
        #[cfg(test)]
        missing: BTreeSet<Sha256>,
    },
}

/// The citations of the bundle the worker was actually delivered, when that
/// bundle and every fact it names are still present and canonical in the
/// context store opened from `cas`'s own root (so a scratch CAS used by
/// tests is the very store the staged contract's bundle was kept in).
/// [`DeliveredBundle::Incomplete`] when the delivered bundle or any named
/// fact is absent; a present but undecodable or digest-inconsistent record
/// is an error, never a silent fallback.
fn delivered_cited(cas: &CasMerkleStore, target: &DriftTarget) -> Result<DeliveredBundle, String> {
    let context = crate::coord_store::cas::ContextCas::open(cas.cas().root())?;
    let bundle_digest = &target.held.contract.context.bundle;
    let Some(bytes) = context.get(bundle_digest)? else {
        return Ok(DeliveredBundle::Incomplete {
            #[cfg(test)]
            missing: BTreeSet::new(),
        });
    };
    let bundle = ContextBundle::decode(&bytes)
        .map_err(|error| format!("decode the delivered context bundle {bundle_digest}: {error}"))?;
    let mut facts = BTreeMap::new();
    let mut missing = BTreeSet::new();
    // Scan every named fact before deciding on the fallback: an early miss
    // must not short-circuit verification of the facts that follow, or
    // corruption in a later record would be hidden by the fallback fold.
    for fact_digest in &bundle.facts {
        let Some(bytes) = context.get(fact_digest)? else {
            missing.insert(*fact_digest);
            continue;
        };
        let fact = Fact::decode(&bytes)
            .map_err(|error| format!("decode a delivered fact {fact_digest}: {error}"))?;
        let actual = fact
            .digest()
            .map_err(|error| format!("digest a delivered fact {fact_digest}: {error}"))?;
        if &actual != fact_digest {
            return Err(format!(
                "the context store served {fact_digest} but its canonical record is {actual}"
            ));
        }
        facts.insert(*fact_digest, fact);
    }
    if !missing.is_empty() {
        return Ok(DeliveredBundle::Incomplete {
            #[cfg(test)]
            missing,
        });
    }
    Ok(DeliveredBundle::Complete(cited(&facts)))
}

/// Whether some path of `delta` nests with one of `touched`: only then can
/// a merge probe find a conflict that matters (an untouched path has head
/// equal to base, and merges cleanly).
pub(crate) fn may_conflict(delta: &BTreeSet<RepoPath>, touched: &BTreeSet<RepoPath>) -> bool {
    delta
        .iter()
        .any(|path| touched.iter().any(|other| other.nests_with(path)))
}
