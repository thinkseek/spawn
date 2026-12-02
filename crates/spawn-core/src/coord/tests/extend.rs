#![cfg(test)]

//! `fact_digests`/`cited`: a mission's verified facts by digest, and the
//! files they cite; `extension`: a checkpoint's uncovered paths extend its
//! task's contract unless another task holds them exclusively.

use std::collections::{BTreeMap, BTreeSet};

use super::samples::{PROMPTS, REGISTRY, fact, lease, packet, path, test_fact};
use crate::coord::{
    Canonical, Extension, Fact, FileLockLease, LeaseMode, LeasePath, RepoPath, Sha256, cited,
    extension, fact_digests,
};

fn set(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter().map(|item| path(item)).collect()
}

/// `facts` by digest, as the CLI's bounded fold keys them.
fn by_digest(facts: &[Fact]) -> BTreeMap<Sha256, Fact> {
    facts
        .iter()
        .map(|fact| (fact.digest().expect("digest"), fact.clone()))
        .collect()
}

#[test]
fn only_blob_evidence_is_cited() {
    let facts = by_digest(&packet().facts);
    let digest = fact().digest().expect("digest");
    assert!(fact_digests(&facts).contains(&digest));
    let cited = cited(&facts);
    assert_eq!(cited.len(), 1, "only the blob fact cites a file: {cited:?}");
    assert_eq!(cited.get(&digest), Some(&path(PROMPTS)));
    let test = test_fact(super::samples::C_HEAD).digest().expect("digest");
    assert!(facts.contains_key(&test) && !cited.contains_key(&test));
}

#[test]
fn no_facts_cite_nothing() {
    let facts = BTreeMap::new();
    assert!(fact_digests(&facts).is_empty() && cited(&facts).is_empty());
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
