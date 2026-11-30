//! A mission's context bundle, folded for one task ([`fold`]): the
//! mission's goal and invariants, the decisions in force, the leases its
//! other open tasks hold, and the verified facts its tasks' sealed handoffs
//! established, at most [`MAX_BUNDLE_FACTS`] of them ([`ranked_facts`]:
//! open tasks' first, then the newest handoffs', then by digest; how many
//! were left out is counted, never silent). Written into a contract when
//! it is planned, and folded again when a move of main makes facts it
//! cites stale (the dispatcher's `RefreshFacts` note).
//!
//! The bundle names facts by digest; [`keep`] puts their records in the
//! context store beside the bundle, so `spawn context show <digest>` and a
//! worker's context files can serve each one.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{Canonical, ContextBundle, Fact, Invariant, Sha256, Sibling, fact_digests};
use spawn_postgres::{MissionHandoff, PostgresStore};

use super::cas::ContextCas;

/// Most facts a bundle names: 512 digests are about 38 KiB of its canonical
/// bytes, well under `RECORD_CAP` (64 KiB) with the rest of the bundle.
pub(crate) const MAX_BUNDLE_FACTS: usize = 512;

/// A bundle, the facts it names by digest, and how many facts the mission
/// established that it leaves out ([`MAX_BUNDLE_FACTS`]).
pub(crate) struct Folded {
    pub(crate) bundle: ContextBundle,
    pub(crate) facts: BTreeMap<Sha256, Fact>,
    pub(crate) omitted_facts: usize,
}

/// The facts of `sources` (each: whether its task is open, its handoff's
/// event id, its facts), each once, at most [`MAX_BUNDLE_FACTS`] of them:
/// a fact ranks by the best handoff that holds it, an open task's before a
/// closed one's, then the newer handoff first, then by digest. Returns them
/// by digest and how many were left out.
pub(crate) fn ranked_facts<'a>(
    sources: impl IntoIterator<Item = (bool, i64, &'a [Fact])>,
) -> Result<(BTreeMap<Sha256, Fact>, usize), String> {
    let mut best: BTreeMap<Sha256, ((bool, Reverse<i64>), &Fact)> = BTreeMap::new();
    for (open, event, facts) in sources {
        let rank = (!open, Reverse(event));
        for fact in facts {
            let digest = fact.digest().map_err(|error| error.to_string())?;
            let kept = best.entry(digest).or_insert((rank, fact));
            if rank < kept.0 {
                *kept = (rank, fact);
            }
        }
    }
    let mut order: Vec<_> = best
        .into_iter()
        .map(|(digest, (rank, fact))| (rank, digest, fact))
        .collect();
    order.sort_unstable_by_key(|&(rank, digest, _)| (rank, digest));
    let omitted = order.len().saturating_sub(MAX_BUNDLE_FACTS);
    let facts = order
        .into_iter()
        .take(MAX_BUNDLE_FACTS)
        .map(|(_, digest, fact)| (digest, fact.clone()))
        .collect();
    Ok((facts, omitted))
}

/// [`ranked_facts`] of a mission's latest sealed handoffs.
pub(crate) fn bounded_facts(
    handoffs: &[MissionHandoff],
) -> Result<(BTreeMap<Sha256, Fact>, usize), String> {
    ranked_facts(
        handoffs
            .iter()
            .map(|handoff| (handoff.open, handoff.event, handoff.packet.facts.as_slice())),
    )
}

/// Mission `mission`'s bundle for task `task` (0: one not assigned yet)
/// under `invariants`. It folds the log through its `through_event`: the
/// later of the coordination projections' last event and the last sealed
/// handoff it takes facts from.
pub(crate) fn fold(
    store: &PostgresStore,
    mission: i64,
    task: i64,
    invariants: BTreeSet<Invariant>,
) -> Result<Folded, String> {
    let inputs = store
        .bundle_inputs(mission, task)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("no mission {mission}"))?;
    let handoffs = store
        .mission_handoffs(mission)
        .map_err(|error| error.to_string())?;
    let through_event = handoffs
        .iter()
        .map(|handoff| handoff.event)
        .fold(inputs.through_event, i64::max);
    let (facts, omitted_facts) = bounded_facts(&handoffs)?;
    let bundle = ContextBundle {
        mission,
        through_event,
        goal: Sha256::of(inputs.mission_text.as_bytes()),
        invariants,
        facts: fact_digests(&facts),
        decisions: inputs.decisions.into_iter().collect(),
        siblings: inputs
            .siblings
            .into_iter()
            .map(|(task, lease)| Sibling { task, lease })
            .collect(),
    };
    Ok(Folded {
        bundle,
        facts,
        omitted_facts,
    })
}

/// Keep `folded`'s bundle and every fact it names in `cas`; their digests,
/// the bundle's first.
pub(crate) fn keep(cas: &ContextCas, folded: &Folded) -> Result<Vec<Sha256>, String> {
    let mut kept = vec![cas.put(&folded.bundle)?];
    for (digest, fact) in &folded.facts {
        let put = cas.put(fact)?;
        if put != *digest || fact.digest().ok() != Some(put) {
            return Err(format!("the fact {digest} was kept as {put}"));
        }
        kept.push(put);
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use spawn_core::coord::{
        Canonical, ContextBundle, Evidence, Fact, RECORD_CAP, Sha256, Text, fact_digests,
    };
    use spawn_core::id::CommitId;

    use super::{MAX_BUNDLE_FACTS, ranked_facts};

    fn fact(n: usize) -> Fact {
        Fact {
            claim: Text::new(format!("claim {n}")).expect("a claim"),
            evidence: Evidence::Check {
                name: Text::new("check").expect("a name"),
                commit: CommitId::new("c".repeat(40)).expect("a commit"),
                passed: true,
            },
        }
    }

    fn bundle(facts: std::collections::BTreeSet<Sha256>) -> ContextBundle {
        ContextBundle {
            mission: 1,
            through_event: 1,
            goal: Sha256::of(b"goal"),
            invariants: std::collections::BTreeSet::new(),
            facts,
            decisions: std::collections::BTreeSet::new(),
            siblings: std::collections::BTreeSet::new(),
        }
    }

    #[test]
    fn a_thousand_facts_fold_to_a_bundle_within_the_record_cap() {
        // Ten closed tasks with 90 facts each (older handoffs), then one
        // open task with 100 (an older handoff still): 1,000 facts.
        let closed: Vec<Vec<Fact>> = (0..10)
            .map(|task| (0..90).map(|n| fact(task * 90 + n)).collect())
            .collect();
        let open: Vec<Fact> = (900..1000).map(fact).collect();
        let mut sources: Vec<(bool, i64, &[Fact])> = closed
            .iter()
            .enumerate()
            .map(|(task, facts)| {
                (
                    false,
                    100 + i64::try_from(task).expect("small"),
                    facts.as_slice(),
                )
            })
            .collect();
        sources.push((true, 1, open.as_slice()));
        let (facts, omitted) = ranked_facts(sources.iter().copied()).expect("folds");
        assert_eq!(facts.len(), MAX_BUNDLE_FACTS);
        assert_eq!(omitted, 488);
        for kept in &open {
            assert!(
                facts.contains_key(&kept.digest().expect("a digest")),
                "an open task's fact is kept over closed tasks' newer ones"
            );
        }
        // The newest closed handoffs come next: task 9's facts are all in,
        // task 0's (the oldest) all out.
        assert!(
            closed[9]
                .iter()
                .all(|f| facts.contains_key(&f.digest().expect("a digest")))
        );
        assert!(
            !closed[0]
                .iter()
                .any(|f| facts.contains_key(&f.digest().expect("a digest")))
        );
        let bounded = bundle(fact_digests(&facts));
        let bytes = bounded.encode().expect("within the cap");
        assert!(bytes.len() <= RECORD_CAP, "{} bytes", bytes.len());
        bounded.digest().expect("a digest");
        // Unbounded, the same facts would not encode at all.
        let all: std::collections::BTreeSet<Sha256> = (0..1000)
            .map(|n| fact(n).digest().expect("a digest"))
            .collect();
        assert!(
            bundle(all).digest().is_err(),
            "1,000 digests exceed the cap"
        );
        // The same sources in another order fold to the same facts.
        sources.reverse();
        assert_eq!(ranked_facts(sources).expect("folds").0, facts);
    }

    #[test]
    fn a_fact_in_two_handoffs_ranks_by_the_better_one_and_counts_once() {
        let shared = vec![fact(1)];
        let (facts, omitted) =
            ranked_facts([(false, 5, shared.as_slice()), (true, 1, shared.as_slice())])
                .expect("folds");
        assert_eq!((facts.len(), omitted), (1, 0));
    }
}
