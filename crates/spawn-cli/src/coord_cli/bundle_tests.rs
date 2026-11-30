//! The bundle's bounds: at most `MAX_BUNDLE_FACTS` facts, ranked (open
//! tasks' first, then the newest handoffs'), and canonical bytes within
//! `RECORD_CAP` however many leases the mission's other tasks hold, with
//! every item left out counted.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{
    Canonical, ContextBundle, Evidence, Fact, FileLockLease, LeaseMode, LeasePath, RECORD_CAP,
    RepoPath, Sha256, Sibling, Text,
};
use spawn_core::id::CommitId;

use super::bundle::{MAX_BUNDLE_FACTS, Omitted, fit, ranked_facts};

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

fn digest(fact: &Fact) -> Sha256 {
    fact.digest().expect("a digest")
}

fn bundle(facts: BTreeSet<Sha256>, siblings: BTreeSet<Sibling>) -> ContextBundle {
    ContextBundle {
        mission: 1,
        through_event: 1,
        goal: Sha256::of(b"goal"),
        invariants: BTreeSet::new(),
        facts,
        decisions: (0..16u8).map(|n| Sha256::of(&[n])).collect(),
        siblings,
    }
}

/// `count` shared file leases of other tasks, one per task, on long paths.
fn siblings(count: i64) -> BTreeSet<Sibling> {
    (1..=count)
        .map(|task| Sibling {
            task,
            lease: FileLockLease {
                path: LeasePath::File(
                    RepoPath::new(format!(
                        "crates/spawn-cli/src/area_{task}/a_module_with_a_long_name.rs"
                    ))
                    .expect("a path"),
                ),
                mode: LeaseMode::Shared,
            },
        })
        .collect()
}

#[test]
fn a_thousand_facts_fold_to_a_bundle_within_the_record_cap() {
    // Ten closed tasks with 90 facts each (newer handoffs), then one open
    // task with 100 (an older handoff): 1,000 facts.
    let closed: Vec<Vec<Fact>> = (0..10)
        .map(|task| (0..90).map(|n| fact(task * 90 + n)).collect())
        .collect();
    let open: Vec<Fact> = (900..1000).map(fact).collect();
    let mut sources: Vec<(bool, i64, &[Fact])> = closed
        .iter()
        .zip(100..)
        .map(|(facts, event)| (false, event, facts.as_slice()))
        .collect();
    sources.push((true, 1, open.as_slice()));
    let (ranked, omitted) = ranked_facts(sources.iter().copied()).expect("folds");
    assert_eq!(ranked.len(), MAX_BUNDLE_FACTS);
    assert_eq!(omitted, 488);
    let facts: BTreeMap<Sha256, Fact> = ranked.iter().cloned().collect();
    assert!(
        open.iter().all(|kept| facts.contains_key(&digest(kept))),
        "an open task's fact is kept over closed tasks' newer ones"
    );
    // The newest closed handoffs come next: task 9's facts are all in,
    // task 0's (the oldest) all out.
    assert!(closed[9].iter().all(|f| facts.contains_key(&digest(f))));
    assert!(!closed[0].iter().any(|f| facts.contains_key(&digest(f))));
    let bounded = bundle(facts.keys().copied().collect(), BTreeSet::new());
    assert!(bounded.encode().expect("within the cap").len() <= RECORD_CAP);
    // Unbounded, the same facts would not encode at all.
    let all = (0..1000).map(|n| digest(&fact(n))).collect();
    assert!(bundle(all, BTreeSet::new()).digest().is_err());
    // The same sources in another order rank the same.
    sources.reverse();
    assert_eq!(ranked_facts(sources).expect("folds").0, ranked);
}

#[test]
fn a_fact_in_two_handoffs_ranks_by_the_better_one_and_counts_once() {
    let shared = vec![fact(1)];
    let (ranked, omitted) =
        ranked_facts([(false, 5, shared.as_slice()), (true, 1, shared.as_slice())]).expect("folds");
    assert_eq!((ranked.len(), omitted), (1, 0));
}

#[test]
fn a_mission_with_many_siblings_fits_the_record_cap() {
    // 512 facts and 2,000 other tasks' leases: far over 64 KiB.
    let ranked: Vec<Sha256> = (0..MAX_BUNDLE_FACTS).map(|n| digest(&fact(n))).collect();
    let mut over = bundle(ranked.iter().copied().collect(), siblings(2000));
    assert!(
        over.digest().is_err(),
        "the untrimmed bundle is past the cap"
    );
    let omitted = fit(&mut over, ranked).expect("fits");
    let bytes = over.encode().expect("within the cap");
    assert!(bytes.len() <= RECORD_CAP, "{} bytes", bytes.len());
    over.digest().expect("a digest");
    // Every fact went before any sibling did; decisions were kept; the
    // siblings kept are the oldest tasks', every one left out counted.
    assert_eq!(omitted.facts, MAX_BUNDLE_FACTS);
    assert!(over.facts.is_empty());
    assert_eq!(omitted.decisions, 0);
    assert_eq!(over.decisions.len(), 16);
    assert_eq!(over.siblings.len() + omitted.siblings, 2000);
    let kept: Vec<i64> = over.siblings.iter().map(|sibling| sibling.task).collect();
    let expected: Vec<i64> = (1..=i64::try_from(kept.len()).expect("small")).collect();
    assert_eq!(kept, expected);
    // As little as needed: one more sibling would not fit.
    let mut one_more = over.clone();
    one_more
        .siblings
        .extend(siblings(2000).into_iter().nth(kept.len()));
    assert!(one_more.digest().is_err());
}

#[test]
fn facts_go_lowest_ranked_first_and_a_bundle_that_fits_is_left_alone() {
    let ranked: Vec<Sha256> = (0..MAX_BUNDLE_FACTS).map(|n| digest(&fact(n))).collect();
    let mut fits = bundle(ranked.iter().copied().collect(), siblings(10));
    let before = fits.clone();
    assert_eq!(fit(&mut fits, ranked.clone()), Ok(Omitted::default()));
    assert_eq!(fits, before);
    // Enough siblings to push some facts out, but not all of them.
    let mut tight = bundle(ranked.iter().copied().collect(), siblings(300));
    let omitted = fit(&mut tight, ranked.clone()).expect("fits");
    assert!(
        omitted.facts > 0 && omitted.facts < MAX_BUNDLE_FACTS,
        "{omitted:?}"
    );
    assert_eq!((omitted.siblings, omitted.decisions), (0, 0));
    let kept = MAX_BUNDLE_FACTS - omitted.facts;
    assert!(ranked[..kept].iter().all(|d| tight.facts.contains(d)));
    assert!(!ranked[kept..].iter().any(|d| tight.facts.contains(d)));
    assert!(tight.encode().expect("within the cap").len() <= RECORD_CAP);
    assert!(
        omitted.any()
            && omitted
                .line()
                .starts_with(&format!("{} fact(s)", omitted.facts))
    );
}
