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
fn repo_path_and_lease_conflict_contracts() {
    for p in [
        "a.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
        "a/b/c/d/e/f",
        "x-y_z.9.rs",
        "UPPER.DIR/File.MD",
        "a b/file name.rs",
        "a/GIT/b",
        "a/b.git/c",
        "git/x.rs",
        "a/gitdir/b",
    ] {
        assert_eq!(RepoPath::new(p).unwrap().as_str(), p, "should accept {p:?}");
    }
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
    assert!(RepoPath::new("a".repeat(REPO_PATH_CAP + 1)).is_err());
    assert!(RepoPath::new("a".repeat(REPO_PATH_CAP)).is_ok());

    let dir = rp("crates/spawn-core/src");
    assert!(rp("crates/spawn-core/src/lib.rs").is_within(&dir));
    assert!(rp("crates/spawn-core/src/redact.rs").is_within(&dir));
    assert!(rp("crates/spawn-core/src").is_within(&dir));
    assert!(!rp("crates/spawn-core").is_within(&dir));
    assert!(!rp("crates/spawn-core2/src/x.rs").is_within(&dir));
    let a = rp("a/b");
    assert!(a.nests_with(&rp("a/b/c")) && rp("a/b/c").nests_with(&a));
    assert!(!a.nests_with(&rp("a/bc")) && !a.nests_with(&rp("x/a/b")));

    let f = LeasePath::File(rp("a/b.rs"));
    assert!(f.covers(&rp("a/b.rs")) && !f.covers(&rp("a/c.rs")) && !f.covers(&rp("a/b.rs/x")));
    let d = LeasePath::Dir(rp("a/b"));
    assert!(d.covers(&rp("a/b")) && d.covers(&rp("a/b/c.rs")) && d.covers(&rp("a/b/c/d/e.rs")));
    assert!(!d.covers(&rp("a/bc.rs")) && !d.covers(&rp("a/c.rs")));

    for (x, y, expected) in [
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
        assert_eq!((x.overlaps(&y), y.overlaps(&x)), (expected, expected));
    }
}

#[test]
fn lease_conflict_matrix() {
    use LeaseMode::*;
    for (x, y, conflict) in [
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
        assert_eq!(leases_conflict(&x, &y), conflict);
    }
}

#[test]
fn primitives_wire_caps_and_drift_classification_contracts() {
    assert_eq!(Text::<16>::new("hello").unwrap().as_str(), "hello");
    assert!(Text::<3>::new("abcd").is_err() && Text::<3>::new("abc").is_ok());
    assert!(Text::<4>::new("héllo").is_err() && Text::<8>::new("héllo").is_ok());
    assert_eq!(NonEmpty::new(vec![1u32, 2]).unwrap().as_slice(), &[1, 2]);
    assert!(NonEmpty::new(Vec::<u32>::new()).is_err());
    assert_eq!(
        NonEmpty::new(BTreeSet::from([rp("a"), rp("b")]))
            .unwrap()
            .len(),
        2
    );
    assert_eq!(MAGIC, b"spawn-context-v1\n");
    assert_eq!(
        (RECORD_CAP, WAKE_CAP, DECISION_CAP),
        (64 * 1024, 12 * 1024, 2 * 1024)
    );
    let digest = Sha256::of(b"abc");
    assert_eq!((digest, digest.as_bytes().len()), (Sha256::of(b"abc"), 32));
    assert_ne!(digest, Sha256::of(b"abd"));

    let (empty_l, empty_p, empty_c) = (BTreeSet::new(), BTreeSet::new(), BTreeMap::new());
    let a = paths(&["a.rs"]);
    assert!(classify(&a, &empty_l, &empty_p, &empty_c, &empty_p).is_none());

    let fact = Sha256::of(b"fact");
    let cited = BTreeMap::from([(fact, rp("a.rs"))]);
    assert!(matches!(
        classify(&a, &empty_l, &empty_p, &cited, &empty_p),
        Some(DriftAction::RefreshFacts { stale }) if stale.contains(&fact)
    ));
    assert!(matches!(
        classify(&a, &empty_l, &a, &empty_c, &empty_p),
        Some(DriftAction::Rebase { paths }) if paths.contains(&rp("a.rs"))
    ));

    let replan = classify(
        &a,
        &leases(&[("a.rs", LeaseMode::Exclusive)]),
        &empty_p,
        &empty_c,
        &empty_p,
    )
    .expect("an action");
    assert!(matches!(replan, DriftAction::Replan(_)));
    let json = serde_json::to_string(&replan).unwrap();
    assert!(json.contains("a.rs") && json.contains("replan"), "{json}");

    assert!(matches!(
        classify(&a, &empty_l, &a, &empty_c, &a),
        Some(DriftAction::Replan(_))
    ));
    let delta = paths(&["a/b.rs"]);
    assert!(matches!(
        classify(
            &delta,
            &BTreeSet::from([dir_lease("a", LeaseMode::Exclusive)]),
            &empty_p,
            &empty_c,
            &empty_p
        ),
        Some(DriftAction::Replan(_))
    ));
    assert!(matches!(
        classify(
            &delta,
            &leases(&[("a", LeaseMode::Shared)]),
            &delta,
            &empty_c,
            &empty_p
        ),
        Some(DriftAction::Rebase { .. })
    ));
}

#[test]
fn contract_split_ref_validates_budget_invariants() {
    use spawn_core::coord::ContractSplitRef;
    let parent = Sha256::of(b"parent");
    let ok: ContractSplitRef = serde_json::from_value(serde_json::json!({
        "parent_contract": parent.to_string(),
        "parent_depth": 0,
        "parent_budget": 2,
        "allocated_budget": 1
    }))
    .expect("valid split ref");
    assert!(ok.validate().is_ok());
    assert_eq!(
        serde_json::from_value::<ContractSplitRef>(serde_json::to_value(&ok).unwrap()).unwrap(),
        ok
    );
    for (parent_budget, allocated_budget) in [(0, 1), (2, 0), (2, 3)] {
        let bad = serde_json::json!({
            "parent_contract": parent.to_string(),
            "parent_depth": 0,
            "parent_budget": parent_budget,
            "allocated_budget": allocated_budget
        });
        assert!(
            serde_json::from_value::<ContractSplitRef>(bad).is_err(),
            "parent_budget={parent_budget} allocated_budget={allocated_budget}"
        );
    }
}
