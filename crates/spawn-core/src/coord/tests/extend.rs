#![cfg(test)]

//! `fold_facts`/`cited`: a mission's verified facts, each once, and the
//! files they cite; `extension`: a checkpoint's uncovered paths extend its
//! task's contract unless another task holds them exclusively.

use std::collections::BTreeSet;

use super::samples::{PROMPTS, REGISTRY, fact, lease, packet, path, test_fact};
use crate::coord::{
    Canonical, Extension, FileLockLease, LeaseMode, LeasePath, RepoPath, cited, extension,
    fact_digests, fold_facts,
};

fn set(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter().map(|item| path(item)).collect()
}

#[test]
fn facts_fold_once_by_digest_and_only_blob_evidence_is_cited() {
    let first = packet();
    let mut second = packet();
    second.task = 613;
    let facts = fold_facts(&[first.clone(), second]).expect("folds");
    assert_eq!(
        facts.len(),
        first.facts.len(),
        "the same fact in two packets is one fact"
    );
    let digest = fact().digest().expect("digest");
    assert!(fact_digests(&facts).contains(&digest));
    let cited = cited(&facts);
    assert_eq!(cited.len(), 1, "only the blob fact cites a file: {cited:?}");
    assert_eq!(cited.get(&digest), Some(&path(PROMPTS)));
    let test = test_fact(super::samples::C_HEAD).digest().expect("digest");
    assert!(facts.contains_key(&test) && !cited.contains_key(&test));
}

#[test]
fn no_packets_fold_no_facts() {
    let facts = fold_facts(&[]).expect("folds");
    assert!(facts.is_empty() && cited(&facts).is_empty());
}

fn own() -> BTreeSet<FileLockLease> {
    [lease(
        LeasePath::Dir(path("crates/spawn-cli/src/deliver")),
        LeaseMode::Exclusive,
    )]
    .into_iter()
    .collect()
}

#[test]
fn covered_paths_change_nothing() {
    let touched = set(&["crates/spawn-cli/src/deliver/prompts.rs"]);
    assert_eq!(extension(&touched, &own(), &[]), Extension::default());
    assert_eq!(Extension::default().extended(&own()), None);
}

#[test]
fn an_uncovered_path_nobody_holds_extends_as_a_shared_file_lease() {
    let touched = set(&["crates/spawn-cli/src/deliver/prompts.rs", REGISTRY]);
    // Another task holds the registry shared: shared with shared extends.
    let holders = [(
        700,
        lease(LeasePath::File(path(REGISTRY)), LeaseMode::Shared),
    )];
    let out = extension(&touched, &own(), &holders);
    assert_eq!(out.extend, set(&[REGISTRY]));
    assert!(out.blocked.is_empty());
    let next = out.extended(&own()).expect("a new revision");
    assert!(next.contains(&lease(LeasePath::File(path(REGISTRY)), LeaseMode::Shared)));
    assert_eq!(next.len(), own().len() + 1);
}

#[test]
fn an_uncovered_path_held_exclusively_blocks_and_names_its_holder() {
    let touched = set(&["web/public/sw.js", "web/src/app.ts"]);
    let holders = [
        (
            701,
            lease(LeasePath::Dir(path("web/public")), LeaseMode::Exclusive),
        ),
        (
            702,
            lease(LeasePath::File(path("web/src/app.ts")), LeaseMode::Shared),
        ),
    ];
    let out = extension(&touched, &own(), &holders);
    assert_eq!(out.extend, set(&["web/src/app.ts"]));
    assert_eq!(out.blocked.len(), 1);
    assert_eq!(out.blocked.get(&701), Some(&set(&["web/public/sw.js"])));
}

#[test]
fn a_path_under_two_exclusive_holders_names_both_and_never_extends() {
    let touched = set(&["docs/a.md"]);
    let holders = [
        (
            703,
            lease(LeasePath::Dir(path("docs")), LeaseMode::Exclusive),
        ),
        (
            704,
            lease(LeasePath::File(path("docs/a.md")), LeaseMode::Exclusive),
        ),
    ];
    let out = extension(&touched, &BTreeSet::new(), &holders);
    assert!(out.extend.is_empty());
    assert_eq!(
        out.blocked.keys().copied().collect::<Vec<_>>(),
        vec![703, 704]
    );
}
