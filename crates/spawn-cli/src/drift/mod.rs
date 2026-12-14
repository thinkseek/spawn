//! Drift judgement for open contracted tasks on main moves and sibling checkpoints.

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

pub(crate) fn open_d6() -> Result<CasMerkleStore, String> {
    let dir = crate::coord_store::cas::ContextCas::locate(None)?;
    CasMerkleStore::open(&dir).map_err(|e| format!("open the D6 store at {}: {e}", dir.display()))
}

pub(crate) struct Measured<'a> {
    pub(crate) base: D6Tree<'a>,
    pub(crate) head: D6Tree<'a>,
}

impl<'a> Measured<'a> {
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
            .map_err(|e| e.to_string())?
        {
            TaskMerge::UnknownCheckpoint => return Ok(None),
            TaskMerge::Unmerged => {
                D6Tree::of_commit(cas, store, target.held.contract.base.commit.as_str())?
            }
            TaskMerge::Merged(merge) => D6Tree::merged_main(cas, store, &merge)?,
        };
        Ok(Some(Self {
            base,
            head: D6Tree::of_commit(cas, store, head)?,
        }))
    }

    pub(crate) fn touched(&self) -> Result<BTreeSet<RepoPath>, String> {
        let mut paths = self.base.touched(&self.head)?;
        paths.retain(|p| p.as_str() != spawn_core::coord::handoff::HANDOFF_PATH);
        Ok(paths)
    }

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
        .map_err(|e| format!("probe the merge: {e}"))?
        .into_iter()
        .map(|c| {
            let text = c
                .path
                .as_str()
                .ok_or_else(|| format!("the conflict at {} is not UTF-8", c.path.shown()))?;
            RepoPath::new(text).map_err(|e| format!("the conflict at {text}: {e}"))
        })
        .collect()
    }
}

pub(crate) fn cited_by(
    store: &PostgresStore,
    cas: &CasMerkleStore,
    target: &DriftTarget,
) -> Result<BTreeMap<Sha256, RepoPath>, String> {
    match delivered_cited(cas, target)? {
        DeliveredBundle::Complete(cited) => Ok(cited),
        DeliveredBundle::Incomplete { .. } => {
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

enum DeliveredBundle {
    Complete(BTreeMap<Sha256, RepoPath>),
    Incomplete {
        #[cfg(test)]
        missing: BTreeSet<Sha256>,
    },
}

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
        .map_err(|e| format!("decode the delivered context bundle {bundle_digest}: {e}"))?;
    let (mut facts, mut missing) = (BTreeMap::new(), BTreeSet::new());
    for fact_digest in &bundle.facts {
        let Some(bytes) = context.get(fact_digest)? else {
            missing.insert(*fact_digest);
            continue;
        };
        let fact = Fact::decode(&bytes)
            .map_err(|e| format!("decode a delivered fact {fact_digest}: {e}"))?;
        let actual = fact
            .digest()
            .map_err(|e| format!("digest a delivered fact {fact_digest}: {e}"))?;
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

pub(crate) fn may_conflict(delta: &BTreeSet<RepoPath>, touched: &BTreeSet<RepoPath>) -> bool {
    delta
        .iter()
        .any(|path| touched.iter().any(|other| other.nests_with(path)))
}
