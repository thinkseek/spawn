//! Wave S3-1 consolidated black-box matrix for the coordination kernel's
//! pure contracts: bounded repository paths, lease coverage/conflict
//! algebra, bounded text/non-empty collections, wire magic/caps and the
//! `classify` drift decision table.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use spawn_core::coord::{
    FileLockLease, LeaseMode, LeasePath, MAGIC, NonEmpty, RECORD_CAP, RepoPath, Sha256, Text,
    WAKE_CAP, classify, leases_conflict,
};

fn rp(s: &str) -> RepoPath {
    RepoPath::new(s).expect("valid repo path in test")
}

// ---------------------------------------------------------------------------
// RepoPath validation
// ---------------------------------------------------------------------------

#[test]
fn repo_path_accepts_canonical_relative_paths() {
    let ok = [
        "a.rs",
        "crates/spawn-core/src/lib.rs",
        "docs/feature-map/registry.json",
        "a/b/c/d/e/f",
        "x-y_z.9.rs",
        "UPPER.DIR/File.MD",
        "a b/file name.rs",
    ];
    for p in ok {
        assert_eq!(RepoPath::new(p).unwrap().as_str(), p, "should accept {p}");
    }
}

#[test]
fn repo_path_rejects_unsafe_components() {
    let bad = [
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
    ];
    for p in bad {
        assert!(RepoPath::new(p).is_err(), "should reject {p:?}");
    }
    // A component that merely contains "git" is an ordinary name.
    for p in ["a/GIT/b", "a/b.git/c", "git/x.rs", "a/gitdir/b"] {
        assert!(RepoPath::new(p).is_ok(), "should accept {p:?}");
    }
}

#[test]
fn repo_path_rejects_over_capacity() {
    let long = "a".repeat(spawn_core::coord::REPO_PATH_CAP + 1);
    assert!(RepoPath::new(long).is_err());
    let at_cap = "a".repeat(spawn_core::coord::REPO_PATH_CAP);
    assert!(RepoPath::new(at_cap).is_ok());
}

#[test]
fn repo_path_within_and_nesting_are_component_wise() {
    let dir = rp("crates/spawn-core/src");
    assert!(rp("crates/spawn-core/src/lib.rs").is_within(&dir));
    assert!(rp("crates/spawn-core/src/redact.rs").is_within(&dir));
    assert!(!rp("crates/spawn-core").is_within(&dir));
    // A prefix string is not a component prefix.
    assert!(!rp("crates/spawn-core2/src/x.rs").is_within(&dir));
    assert!(rp("crates/spawn-core/src").is_within(&dir)); // self

    let a = rp("a/b");
    assert!(a.nests_with(&rp("a/b/c")));
    assert!(rp("a/b/c").nests_with(&a));
    assert!(!a.nests_with(&rp("a/bc")));
    assert!(!a.nests_with(&rp("x/a/b")));
}

// ---------------------------------------------------------------------------
// Lease coverage and conflict algebra
// ---------------------------------------------------------------------------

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

#[test]
fn lease_path_covers_file_self_and_dir_tree_only() {
    let f = LeasePath::File(rp("a/b.rs"));
    assert!(f.covers(&rp("a/b.rs")));
    assert!(!f.covers(&rp("a/c.rs")));
    assert!(!f.covers(&rp("a/b.rs/x")));

    let d = LeasePath::Dir(rp("a/b"));
    assert!(d.covers(&rp("a/b")));
    assert!(d.covers(&rp("a/b/c.rs")));
    assert!(d.covers(&rp("a/b/c/d/e.rs")));
    assert!(!d.covers(&rp("a/bc.rs")));
    assert!(!d.covers(&rp("a/c.rs")));
}

#[test]
fn lease_overlap_is_symmetric_and_root_based() {
    let cases = [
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
    ];
    for (a, b, expected) in cases {
        assert_eq!(a.overlaps(&b), expected, "{a:?} vs {b:?}");
        assert_eq!(b.overlaps(&a), expected, "symmetry {a:?} vs {b:?}");
    }
}

#[test]
fn lease_conflict_requires_overlap_and_an_exclusive_holder() {
    use LeaseMode::*;
    // shared/shared never conflicts even when overlapping
    assert!(!leases_conflict(
        &dir_lease("a", Shared),
        &file_lease("a/x.rs", Shared)
    ));
    // exclusive anywhere + overlap => conflict
    assert!(leases_conflict(
        &dir_lease("a", Exclusive),
        &file_lease("a/x.rs", Shared)
    ));
    assert!(leases_conflict(
        &file_lease("a/x.rs", Shared),
        &dir_lease("a", Exclusive)
    ));
    assert!(leases_conflict(
        &file_lease("a/x.rs", Exclusive),
        &file_lease("a/x.rs", Shared)
    ));
    assert!(leases_conflict(
        &file_lease("a/x.rs", Exclusive),
        &file_lease("a/x.rs", Exclusive)
    ));
    // no overlap => no conflict regardless of mode
    assert!(!leases_conflict(
        &file_lease("a/x.rs", Exclusive),
        &file_lease("b/y.rs", Exclusive)
    ));
    assert!(!leases_conflict(
        &dir_lease("a", Exclusive),
        &dir_lease("b", Exclusive)
    ));
}

// ---------------------------------------------------------------------------
// Bounded Text and NonEmpty
// ---------------------------------------------------------------------------

#[test]
fn text_is_bounded_and_constructible() {
    let t: Text<16> = Text::new("hello").unwrap();
    assert_eq!(t.as_str(), "hello");
    assert!(Text::<3>::new("abcd").is_err());
    assert!(Text::<3>::new("abc").is_ok());
    // Unicode: "héllo" is 5 chars / 6 bytes, so cap 4 rejects and cap 8 accepts.
    assert!(Text::<4>::new("héllo").is_err() && Text::<8>::new("héllo").is_ok());
}

#[test]
fn nonempty_rejects_empty_and_keeps_items() {
    let ne = NonEmpty::new(vec![1u32, 2]).unwrap();
    assert_eq!(ne.as_slice(), &[1, 2]);
    assert!(NonEmpty::new(Vec::<u32>::new()).is_err());
    let set = NonEmpty::new(BTreeSet::from([rp("a"), rp("b")])).unwrap();
    assert_eq!(set.len(), 2);
}

// ---------------------------------------------------------------------------
// Wire constants and magic
// ---------------------------------------------------------------------------

#[test]
fn wire_magic_and_caps_are_pinned() {
    assert_eq!(MAGIC, b"spawn-context-v1\n");
    assert_eq!(RECORD_CAP, 64 * 1024);
    assert_eq!(WAKE_CAP, 12 * 1024);
    assert_eq!(spawn_core::coord::DECISION_CAP, 2 * 1024);
}

#[test]
fn sha256_is_content_addressed() {
    let a = Sha256::of(b"abc");
    let b = Sha256::of(b"abc");
    let c = Sha256::of(b"abd");
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(a.as_bytes().len(), 32);
}

// ---------------------------------------------------------------------------
// classify drift decision table
// ---------------------------------------------------------------------------

fn paths(items: &[&str]) -> BTreeSet<RepoPath> {
    items.iter().map(|s| rp(s)).collect()
}

fn leases(items: &[(&str, LeaseMode)]) -> BTreeSet<FileLockLease> {
    items.iter().map(|(p, m)| file_lease(p, *m)).collect()
}

#[test]
fn classify_none_when_no_overlap_and_no_cited_change() {
    let delta = paths(&["a.rs"]);
    let out = classify(
        &delta,
        &BTreeSet::new(),
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(out.is_none());
}

#[test]
fn classify_refresh_facts_when_only_cited_file_moved() {
    let fact = Sha256::of(b"fact");
    let mut cited = BTreeMap::new();
    cited.insert(fact, rp("a.rs"));
    let delta = paths(&["a.rs"]);
    let out = classify(
        &delta,
        &BTreeSet::new(),
        &BTreeSet::new(),
        &cited,
        &BTreeSet::new(),
    );
    match out {
        Some(spawn_core::coord::DriftAction::RefreshFacts { stale }) => {
            assert!(stale.contains(&fact));
        }
        other => panic!("expected RefreshFacts, got {other:?}"),
    }
}

#[test]
fn classify_rebase_when_overlap_unlocked_and_clean() {
    let delta = paths(&["a.rs"]);
    // `touched` nests with the delta path so it counts as overlap.
    let touched = paths(&["a.rs"]);
    let out = classify(
        &delta,
        &BTreeSet::new(),
        &touched,
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    match out {
        Some(spawn_core::coord::DriftAction::Rebase { paths }) => {
            assert!(paths.contains(&rp("a.rs")));
        }
        other => panic!("expected Rebase, got {other:?}"),
    }
}

#[test]
fn classify_replan_when_exclusive_lease_blocks() {
    use LeaseMode::*;
    let delta = paths(&["a.rs"]);
    let ls = leases(&[("a.rs", Exclusive)]);
    let out = classify(
        &delta,
        &ls,
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    let action = out.expect("an action");
    assert!(matches!(action, spawn_core::coord::DriftAction::Replan(_)));
    // The serialized decision names both the overlapping and conflicting path.
    let json = serde_json::to_string(&action).unwrap();
    assert!(json.contains("a.rs"), "{json}");
    assert!(json.contains("replan"), "{json}");
}

#[test]
fn classify_replan_when_conflict_set_names_path() {
    let delta = paths(&["a.rs"]);
    // `touched` makes the path overlap; the conflict set then forces Replan.
    let touched = paths(&["a.rs"]);
    let conflicts = paths(&["a.rs"]);
    let out = classify(
        &delta,
        &BTreeSet::new(),
        &touched,
        &BTreeMap::new(),
        &conflicts,
    );
    assert!(matches!(
        out,
        Some(spawn_core::coord::DriftAction::Replan(_))
    ));
}

#[test]
fn classify_ancestor_directory_lease_displaces_file_change() {
    use LeaseMode::*;
    // main changes `a/b.rs`; an exclusive Dir(`a`) lease covers it -> Replan.
    let delta = paths(&["a/b.rs"]);
    let ls = BTreeSet::from([dir_lease("a", Exclusive)]);
    let out = classify(
        &delta,
        &ls,
        &BTreeSet::new(),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(matches!(
        out,
        Some(spawn_core::coord::DriftAction::Replan(_))
    ));

    // A File lease on a parent-ish path does NOT cover a child change.
    let file_parent = leases(&[("a", Shared)]);
    let out2 = classify(
        &delta,
        &file_parent,
        &paths(&["a/b.rs"]),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(matches!(
        out2,
        Some(spawn_core::coord::DriftAction::Rebase { .. })
    ));
}
