#![cfg(test)]

//! The lease algebra: `overlaps` and `leases_conflict` are symmetric, a
//! directory lease covers its subtree component-wise, and `Shared ∩ Shared`
//! never conflicts.

use super::samples::{lease, path};
use crate::coord::{FileLockLease, LeaseMode, LeasePath, leases_conflict};

/// Files and directories that nest, share string prefixes (`a/b`, `a/bc`)
/// and collide exactly, each as a file and a directory lease in both modes.
fn corpus() -> Vec<FileLockLease> {
    let roots = [
        "a",
        "a/b",
        "a/b/c",
        "a/bc",
        "a/b/d",
        "docs/feature-map/registry.json",
        "docs/feature-map",
        "docs",
        "docsx",
        "crates/spawn-cli/src/deliver/prompts.rs",
        "crates/spawn-cli/src/deliver",
        "crates/spawn-cli/src/deliver/tests",
    ];
    let mut out = Vec::new();
    for root in roots {
        for kind in [LeasePath::File, LeasePath::Dir] {
            for mode in [LeaseMode::Exclusive, LeaseMode::Shared] {
                out.push(lease(kind(path(root)), mode));
            }
        }
    }
    out
}

#[test]
fn overlap_and_conflict_are_symmetric() {
    let corpus = corpus();
    for a in &corpus {
        for b in &corpus {
            assert_eq!(
                a.path.overlaps(&b.path),
                b.path.overlaps(&a.path),
                "{a:?} {b:?}"
            );
            assert_eq!(leases_conflict(a, b), leases_conflict(b, a), "{a:?} {b:?}");
        }
    }
}

#[test]
fn shared_shared_never_conflicts_and_any_exclusive_overlap_does() {
    let corpus = corpus();
    let mut shared_overlaps = 0;
    for a in &corpus {
        for b in &corpus {
            let both_shared = matches!((a.mode, b.mode), (LeaseMode::Shared, LeaseMode::Shared));
            shared_overlaps += usize::from(both_shared && a.path.overlaps(&b.path));
            let want = a.path.overlaps(&b.path) && !both_shared;
            assert_eq!(leases_conflict(a, b), want, "{a:?} {b:?}");
        }
    }
    assert!(
        shared_overlaps > 0,
        "the corpus has overlapping shared pairs"
    );
}

#[test]
fn overlap_holds_exactly_when_one_lease_covers_the_others_root() {
    let corpus = corpus();
    for a in &corpus {
        assert!(a.path.overlaps(&a.path), "reflexive: {a:?}");
        for b in &corpus {
            let want = a.path.covers(b.path.root()) || b.path.covers(a.path.root());
            assert_eq!(a.path.overlaps(&b.path), want, "{a:?} {b:?}");
        }
    }
}

#[test]
fn a_file_leases_only_itself() {
    let prompts = LeasePath::File(path("src/prompts.rs"));
    assert!(prompts.covers(&path("src/prompts.rs")));
    for other in [
        "src/prompts.rs.bak",
        "src",
        "src/prompts",
        "other/prompts.rs",
    ] {
        assert!(!prompts.covers(&path(other)), "{other}");
    }
}

#[test]
fn a_directory_leases_itself_and_its_subtree_component_wise() {
    let dir = LeasePath::Dir(path("a/b"));
    for within in ["a/b", "a/b/c", "a/b/c/d.rs"] {
        assert!(dir.covers(&path(within)), "{within}");
    }
    for outside in ["a", "a/bc", "a/bc/d", "a/bb", "b"] {
        assert!(!dir.covers(&path(outside)), "{outside}");
    }
    let docs = LeasePath::Dir(path("docs"));
    assert!(docs.covers(&path("docs/feature-map/registry.json")));
    assert!(!docs.covers(&path("docsx/feature-map/registry.json")));
}

#[test]
fn exact_paths_and_nested_directories_conflict_when_exclusive() {
    for (a, b, want) in [
        (
            LeasePath::File(path("docs/feature-map/registry.json")),
            LeasePath::File(path("docs/feature-map/registry.json")),
            true,
        ),
        (
            LeasePath::File(path("docs/feature-map/registry.json")),
            LeasePath::Dir(path("docs/feature-map")),
            true,
        ),
        (LeasePath::File(path("a")), LeasePath::Dir(path("a")), true),
        (
            LeasePath::Dir(path("crates")),
            LeasePath::Dir(path("crates/spawn-cli")),
            true,
        ),
        (
            LeasePath::Dir(path("crates/spawn-cli")),
            LeasePath::Dir(path("crates/spawn-host")),
            false,
        ),
        (
            LeasePath::Dir(path("a/b")),
            LeasePath::File(path("a/bc")),
            false,
        ),
        (
            LeasePath::File(path("a")),
            LeasePath::File(path("b")),
            false,
        ),
    ] {
        for (mode_a, mode_b) in [
            (LeaseMode::Exclusive, LeaseMode::Exclusive),
            (LeaseMode::Exclusive, LeaseMode::Shared),
            (LeaseMode::Shared, LeaseMode::Exclusive),
        ] {
            let a = lease(a.clone(), mode_a);
            let b = lease(b.clone(), mode_b);
            assert_eq!(leases_conflict(&a, &b), want, "{a:?} {b:?}");
        }
        let a = lease(a, LeaseMode::Shared);
        let b = lease(b, LeaseMode::Shared);
        assert!(!leases_conflict(&a, &b), "{a:?} {b:?}");
    }
}
