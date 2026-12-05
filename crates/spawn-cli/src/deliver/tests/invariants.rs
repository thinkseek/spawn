#![cfg(test)]

//! The contract's path-only invariants, checked before any gate runs:
//! fixtures shaped like task 571 (a protected path, `web/public/sw.js`)
//! and 5e13f115 (an added file the registry does not name) are refused,
//! and so is a change outside the task's leases.

use std::collections::{BTreeMap, BTreeSet};

use spawn_core::coord::{
    FileLockLease, Invariant, LeaseMode, LeasePath, RepoPath, Sha256, TaskContract,
};

use super::super::invariants::{REGISTRY, RegistryFile, Sources, Violation, added, check};
use super::seal::FakeTree;
use super::stub::held;

/// The gate's own protected list, as the controller's checkout holds it.
const PROTECTED: &[u8] = include_bytes!("../../../../../rsi/scenarios/protected");

/// What a check reads: objects by digest and the commit's registry.
#[derive(Default)]
struct FakeSources {
    objects: BTreeMap<Sha256, Vec<u8>>,
    registry: Option<Vec<u8>>,
}

impl Sources for FakeSources {
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        Ok(self.objects.get(digest).cloned())
    }

    fn registry(&self) -> Result<RegistryFile, String> {
        Ok(match &self.registry {
            Some(bytes) => RegistryFile::Bytes(bytes.clone()),
            None => RegistryFile::Unreadable("it holds none".to_string()),
        })
    }
}

/// What a check reads when the host itself cannot answer: every read is
/// an error (a damaged record, a mirror that cannot be held).
struct FailingSources;

impl Sources for FailingSources {
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        Err(format!("the context store holds {digest} damaged"))
    }

    fn registry(&self) -> Result<RegistryFile, String> {
        Err("the mirror is not held".to_string())
    }
}

fn paths(texts: &[&str]) -> BTreeSet<RepoPath> {
    texts
        .iter()
        .map(|text| RepoPath::new(*text).expect("a path"))
        .collect()
}

/// A contract keeping exactly `invariants`, leasing `crates/` exclusively.
fn contract(invariants: &[Invariant]) -> TaskContract {
    let mut contract = held(571, None).contract;
    contract.invariants = invariants.iter().copied().collect();
    contract.leases = [FileLockLease {
        path: LeasePath::Dir(RepoPath::new("crates").expect("a path")),
        mode: LeaseMode::Exclusive,
    }]
    .into_iter()
    .collect();
    contract
}

/// A registry naming `files` under one feature, with the default boundary.
fn registry(files: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "initiative_id": "spawn",
        "boundary": spawn_core::feature_coverage::BoundaryPolicy::default_spawn_boundary(),
        "features": [{
            "id": "cap-x", "title": "X", "kind": "capability", "summary": "x",
            "files": files,
        }],
    }))
    .expect("a registry")
}

#[test]
fn a_task_571_shaped_change_to_a_protected_path_is_refused_before_the_gate() {
    let list = Sha256::of(PROTECTED);
    let sources = FakeSources {
        objects: [(list, PROTECTED.to_vec())].into_iter().collect(),
        ..FakeSources::default()
    };
    let contract = contract(&[Invariant::ProtectedPathsUntouched { list }]);
    let touched = paths(&["web/public/sw.js", "web/src/app.js", "web/test/app.test.js"]);
    assert_eq!(
        check(&contract, &touched, &BTreeSet::new(), &sources).expect("checked"),
        [Violation::Protected {
            list,
            paths: paths(&["web/public/sw.js"]).into_iter().collect(),
        }],
        "web/ is protected but its sources and tests (`!web/src/`, `!web/test/`)"
    );
    let unread = check(
        &contract,
        &touched,
        &BTreeSet::new(),
        &FakeSources::default(),
    )
    .expect("checked");
    assert!(
        matches!(unread.as_slice(), [Violation::ProtectedListUnreadable { list: named, .. }] if *named == list),
        "a list nobody holds protects nothing, so it refuses: {unread:?}"
    );
}

#[test]
fn a_5e13f115_shaped_unregistered_file_is_refused_before_the_gate() {
    let contract = contract(&[Invariant::RegistryCoversFiles {}]);
    let new_file = "crates/spawn-cli/src/deliver/new_module.rs";
    let touched = paths(&[new_file, "crates/spawn-cli/src/deliver/mod.rs"]);
    let new = paths(&[new_file]);
    let unregistered = FakeSources {
        registry: Some(registry(&["crates/spawn-cli/src/deliver/mod.rs"])),
        ..FakeSources::default()
    };
    assert_eq!(
        check(&contract, &touched, &new, &unregistered).expect("checked"),
        [Violation::Unregistered {
            paths: new.iter().cloned().collect()
        }]
    );
    let registered = FakeSources {
        registry: Some(registry(&[new_file])),
        ..FakeSources::default()
    };
    assert!(
        check(&contract, &touched, &new, &registered)
            .expect("checked")
            .is_empty()
    );
    let excluded = paths(&["target/debug/build.log"]);
    assert!(
        check(&contract, &excluded, &excluded, &unregistered)
            .expect("checked")
            .is_empty(),
        "the registry's boundary excludes build output"
    );
    let missing = check(&contract, &touched, &new, &FakeSources::default()).expect("checked");
    assert!(
        matches!(missing.as_slice(), [Violation::RegistryUnreadable { .. }]),
        "{missing:?}"
    );
    assert!(
        check(
            &contract,
            &touched,
            &BTreeSet::new(),
            &FakeSources::default()
        )
        .expect("checked")
        .is_empty(),
        "nothing added: the registry is not read"
    );
}

#[test]
fn a_change_outside_the_tasks_leases_is_refused_before_the_gate() {
    let contract = contract(&[Invariant::LeasesRespected {}, Invariant::BaseTestsKept {}]);
    let touched = paths(&[
        "crates/spawn-core/src/lib.rs",
        "docs/design.md",
        "cratesx/a.rs",
    ]);
    assert_eq!(
        check(
            &contract,
            &touched,
            &BTreeSet::new(),
            &FakeSources::default()
        )
        .expect("checked"),
        [Violation::OutsideLeases {
            paths: paths(&["cratesx/a.rs", "docs/design.md"])
                .into_iter()
                .collect(),
        }],
        "a lease covers by component, never as a string prefix"
    );
    let described = Violation::OutsideLeases {
        paths: paths(&["docs/design.md"]).into_iter().collect(),
    }
    .describe();
    assert!(described.contains("`docs/design.md`"), "{described}");
}

#[test]
fn the_added_files_are_those_the_head_holds_and_the_base_does_not() {
    let head = FakeTree::with_files(&["a.rs", "b.rs"]);
    let base = FakeTree::with_files(&["a.rs", "gone.rs"]);
    let touched = paths(&["a.rs", "b.rs", "gone.rs"]);
    assert_eq!(added(&touched, &head, &base), Ok(paths(&["b.rs"])));
    assert_eq!(REGISTRY, "docs/feature-map/registry.json");
}

/// A read the host itself could not make is no violation of the worker's:
/// the check hands back an error, so the seal waits for a later pass
/// rather than refuse a draft for want of a list or a registry.
#[test]
fn a_source_the_host_cannot_read_is_an_error_not_a_violation() {
    let list = Sha256::of(PROTECTED);
    let protected = contract(&[Invariant::ProtectedPathsUntouched { list }]);
    let touched = paths(&["web/public/sw.js"]);
    let unread = check(&protected, &touched, &BTreeSet::new(), &FailingSources);
    assert!(
        matches!(&unread, Err(why) if why.contains("damaged")),
        "{unread:?}"
    );
    let covers = contract(&[Invariant::RegistryCoversFiles {}]);
    let new_file = paths(&["crates/spawn-cli/src/deliver/new_module.rs"]);
    let unheld = check(&covers, &new_file, &new_file, &FailingSources);
    assert!(
        matches!(&unheld, Err(why) if why.contains("not held")),
        "{unheld:?}"
    );
    // A source that answers with nothing is the worker's refusal still.
    let absent = check(&covers, &new_file, &new_file, &FakeSources::default()).expect("checked");
    assert!(
        matches!(absent.as_slice(), [Violation::RegistryUnreadable { .. }]),
        "{absent:?}"
    );
}
