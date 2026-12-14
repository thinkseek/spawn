//! Black-box matrix for coordination kernel pure contracts.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{
    DECISION_CAP, DriftAction, FileLockLease, LeaseMode, LeasePath, MAGIC, NonEmpty, RECORD_CAP,
    REPO_PATH_CAP, RepoPath, Sha256, Text, WAKE_CAP, classify, leases_conflict,
};

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).expect("valid repo path")
}

fn file_lease(p: &str, mode: LeaseMode) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(rp(p)),
        mode,
    }
}

fn dir_lease(p: &str, mode: LeaseMode) -> FileLockLease {
    FileLockLease {
        path: LeasePath::Dir(rp(p)),
        mode,
    }
}

fn paths(items: &[&str]) -> BTreeSet<RepoPath> {
    items.iter().map(|s| rp(s)).collect()
}

fn leases(items: &[(&str, LeaseMode)]) -> BTreeSet<FileLockLease> {
    items.iter().map(|(p, m)| file_lease(p, *m)).collect()
}

#[test]
fn repo_path_accepts_canonical_relative_paths() {
    for p in [
        "a.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
        "a/b/c/d/e/f",
        "x-y_z.9.rs",
        "UPPER.DIR/File.MD",
        "a b/file name.rs",
    ] {
        assert_eq!(RepoPath::new(p).unwrap().as_str(), p);
    }
}

#[test]
fn repo_path_rejects_unsafe_components() {
    for p in [
        "",
        "/abs/path.rs",
        "trailing/",
        "a//b.rs",
        "./a.rs",
        "a/./b.rs",
        "a/../b.rs",
        "../x.rs",
        "a/.git/b",
        "a/.GIT/b",
        "a/.git./c",
        "a/.git /c",
        "a/\t/b",
        "a\n/b",
        "a\x00b",
    ] {
        assert!(RepoPath::new(p).is_err(), "should reject {p:?}");
    }
    for p in ["a/GIT/b", "a/b.git/c", "git/x.rs", "a/gitdir/b"] {
        assert!(RepoPath::new(p).is_ok(), "should accept {p:?}");
    }
}

#[test]
fn repo_path_rejects_over_capacity() {
    assert!(RepoPath::new("a".repeat(REPO_PATH_CAP + 1)).is_err());
    assert!(RepoPath::new("a".repeat(REPO_PATH_CAP)).is_ok());
}

#[test]
fn repo_path_within_and_nesting_are_component_wise() {
    let dir = rp("crates/spawn-core/src");
    assert!(rp("crates/spawn-core/src/lib.rs").is_within(&dir));
    assert!(rp("crates/spawn-core/src/redact.rs").is_within(&dir));
    assert!(!rp("crates/spawn-core").is_within(&dir));
    assert!(!rp("crates/spawn-core2/src/x.rs").is_within(&dir));
    assert!(rp("crates/spawn-core/src").is_within(&dir));

    let a = rp("a/b");
    assert!(a.nests_with(&rp("a/b/c")) && rp("a/b/c").nests_with(&a));
    assert!(!a.nests_with(&rp("a/bc")) && !a.nests_with(&rp("x/a/b")));
}

#[test]
fn lease_path_covers_file_self_and_dir_tree_only() {
    let f = LeasePath::File(rp("a/b.rs"));
    assert!(f.covers(&rp("a/b.rs")) && !f.covers(&rp("a/c.rs")) && !f.covers(&rp("a/b.rs/x")));

    let d = LeasePath::Dir(rp("a/b"));
    assert!(d.covers(&rp("a/b")) && d.covers(&rp("a/b/c.rs")) && d.covers(&rp("a/b/c/d/e.rs")));
    assert!(!d.covers(&rp("a/bc.rs")) && !d.covers(&rp("a/c.rs")));
}

#[test]
fn lease_overlap_is_symmetric_and_root_based() {
    for (a, b, expected) in [
        (
            LeasePath::File(rp("a/x.rs")),
            LeasePath::File(rp("a/x.rs")),
            true,
        ),
        (
            LeasePath::File(rp("a/x.rs")),
            LeasePath::File(rp("a/y.rs")),
            false,
        ),
        (LeasePath::Dir(rp("a")), LeasePath::File(rp("a/x.rs")), true),
        (LeasePath::File(rp("a/x.rs")), LeasePath::Dir(rp("a")), true),
        (LeasePath::Dir(rp("a/b")), LeasePath::Dir(rp("a")), true),
        (LeasePath::Dir(rp("a/b")), LeasePath::Dir(rp("a/c")), false),
        (LeasePath::File(rp("a/b")), LeasePath::Dir(rp("a/b")), true),
    ] {
        assert_eq!(a.overlaps(&b), expected);
        assert_eq!(b.overlaps(&a), expected);
    }
}

#[test]
fn lease_conflict_requires_overlap_and_an_exclusive_holder() {
    use LeaseMode::*;
    for (a, b, conflict) in [
        (dir_lease("a", Shared), file_lease("a/x.rs", Shared), false),
        (
            dir_lease("a", Exclusive),
            file_lease("a/x.rs", Shared),
            true,
        ),
        (
            file_lease("a/x.rs", Shared),
            dir_lease("a", Exclusive),
            true,
        ),
        (
            file_lease("a/x.rs", Exclusive),
            file_lease("a/x.rs", Shared),
            true,
        ),
        (
            file_lease("a/x.rs", Exclusive),
            file_lease("a/x.rs", Exclusive),
            true,
        ),
        (
            file_lease("a/x.rs", Exclusive),
            file_lease("b/y.rs", Exclusive),
            false,
        ),
        (dir_lease("a", Exclusive), dir_lease("b", Exclusive), false),
    ] {
        assert_eq!(leases_conflict(&a, &b), conflict);
    }
}

#[test]
fn text_is_bounded_and_constructible() {
    assert_eq!(Text::<16>::new("hello").unwrap().as_str(), "hello");
    assert!(Text::<3>::new("abcd").is_err() && Text::<3>::new("abc").is_ok());
    assert!(Text::<4>::new("héllo").is_err() && Text::<8>::new("héllo").is_ok());
}

#[test]
fn nonempty_rejects_empty_and_keeps_items() {
    assert_eq!(NonEmpty::new(vec![1u32, 2]).unwrap().as_slice(), &[1, 2]);
    assert!(NonEmpty::new(Vec::<u32>::new()).is_err());
    assert_eq!(
        NonEmpty::new(BTreeSet::from([rp("a"), rp("b")]))
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn wire_magic_and_caps_are_pinned() {
    assert_eq!(MAGIC, b"spawn-context-v1\n");
    assert_eq!(RECORD_CAP, 64 * 1024);
    assert_eq!(WAKE_CAP, 12 * 1024);
    assert_eq!(DECISION_CAP, 2 * 1024);
}

#[test]
fn sha256_is_content_addressed() {
    let a = Sha256::of(b"abc");
    assert_eq!(a, Sha256::of(b"abc"));
    assert_ne!(a, Sha256::of(b"abd"));
    assert_eq!(a.as_bytes().len(), 32);
}

#[test]
fn classify_none_when_no_overlap_and_no_cited_change() {
    assert!(
        classify(
            &paths(&["a.rs"]),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new()
        )
        .is_none()
    );
}

#[test]
fn classify_refresh_facts_when_only_cited_file_moved() {
    let fact = Sha256::of(b"fact");
    let cited = BTreeMap::from([(fact, rp("a.rs"))]);
    let out = classify(
        &paths(&["a.rs"]),
        &BTreeSet::new(),
        &BTreeSet::new(),
        &cited,
        &BTreeSet::new(),
    );
    assert!(matches!(out, Some(DriftAction::RefreshFacts { stale }) if stale.contains(&fact)));
}

#[test]
fn classify_rebase_when_overlap_unlocked_and_clean() {
    let out = classify(
        &paths(&["a.rs"]),
        &BTreeSet::new(),
        &paths(&["a.rs"]),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(matches!(out, Some(DriftAction::Rebase { paths }) if paths.contains(&rp("a.rs"))));
}

#[test]
fn classify_replan_when_exclusive_lease_blocks() {
    let out = classify(
        &paths(&["a.rs"]),
        &leases(&[("a.rs", LeaseMode::Exclusive)]),
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    let action = out.expect("an action");
    assert!(matches!(action, DriftAction::Replan(_)));
    let json = serde_json::to_string(&action).unwrap();
    assert!(json.contains("a.rs") && json.contains("replan"), "{json}");
}

#[test]
fn classify_replan_when_conflict_set_names_path() {
    let out = classify(
        &paths(&["a.rs"]),
        &BTreeSet::new(),
        &paths(&["a.rs"]),
        &BTreeMap::new(),
        &paths(&["a.rs"]),
    );
    assert!(matches!(out, Some(DriftAction::Replan(_))));
}

#[test]
fn classify_ancestor_directory_lease_displaces_file_change() {
    let delta = paths(&["a/b.rs"]);
    let out = classify(
        &delta,
        &BTreeSet::from([dir_lease("a", LeaseMode::Exclusive)]),
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(matches!(out, Some(DriftAction::Replan(_))));

    let out2 = classify(
        &delta,
        &leases(&[("a", LeaseMode::Shared)]),
        &paths(&["a/b.rs"]),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(matches!(out2, Some(DriftAction::Rebase { .. })));
}
