#![cfg(test)]

//! `classify` fed by the real queries, as the integrator will feed it:
//! `changed_paths` for what main and the task each changed since the base,
//! `predict_conflicts` for what collides. Directory/file collisions put the
//! three on different paths (`p`, `p/x`), so they meet only by nesting.

use std::collections::{BTreeMap, BTreeSet};

use spawn_cas::{Digest, TreeMutation};
use spawn_core::coord::{
    DriftAction, FileLockLease, LeaseMode, LeasePath, NonEmpty, Replan, RepoPath, classify,
};

use super::{base, file};
use crate::cas_merkle::CasMerkleStore;
use crate::merkle_merge::{MergeOptions, predict_conflicts};
use crate::scratch::Scratch;
use crate::tree_path::TreePath;

fn repo_paths<'a>(paths: impl IntoIterator<Item = &'a TreePath>) -> BTreeSet<RepoPath> {
    paths
        .into_iter()
        .map(|path| RepoPath::new(path.shown()).expect("repository path"))
        .collect()
}

fn set(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter()
        .map(|path| RepoPath::new(*path).expect("repository path"))
        .collect()
}

fn non_empty(list: &[&str]) -> NonEmpty<BTreeSet<RepoPath>> {
    NonEmpty::new(set(list)).expect("non-empty")
}

fn replan(overlap: &[&str], conflicts: &[&str]) -> DriftAction {
    DriftAction::Replan(Replan::new(non_empty(overlap), non_empty(conflicts)).expect("a subset"))
}

/// What main moving from `base` to `main` asks of a task at `task` that
/// holds `leases` and cites no file, and the conflict paths predicted.
fn drift(
    store: &CasMerkleStore,
    leases: &BTreeSet<FileLockLease>,
    base: &Digest,
    main: &Digest,
    task: &Digest,
) -> (Option<DriftAction>, BTreeSet<RepoPath>) {
    let delta_main = repo_paths(&store.changed_paths(base, main).expect("main's delta"));
    let touched = repo_paths(&store.changed_paths(base, task).expect("the task's delta"));
    let predicted =
        predict_conflicts(store, base, main, task, &MergeOptions::default()).expect("predict");
    let conflicts = repo_paths(predicted.iter().map(|conflict| &conflict.path));
    let action = classify(&delta_main, leases, &touched, &BTreeMap::new(), &conflicts);
    (action, conflicts)
}

#[test]
fn directory_file_collisions_are_replanned() {
    let scratch = Scratch::new("predict-drift");
    let store = CasMerkleStore::open(scratch.join("cas")).expect("open");
    let base = base(&store);
    let tree = |mutations: &[TreeMutation]| {
        store
            .apply_mutations(&base, mutations)
            .expect("edited tree")
    };

    // Main adds the file `node` where the task adds `node/x`: main changed
    // `node`, the task `node/x`, and the merge collides at `node`.
    let main = tree(&[file(&store, "node", "x\n")]);
    let task = tree(&[file(&store, "node/x", "y\n")]);
    let no_leases = BTreeSet::new();
    let (action, conflicts) = drift(&store, &no_leases, &base, &main, &task);
    assert_eq!(conflicts, set(&["node"]));
    assert_eq!(action, Some(replan(&["node"], &["node"])));

    // Main turns the directory `deep/a` into a file while the task edits
    // `deep/a/b/c.rs`: main changed both paths, the task only the file.
    let main = tree(&[file(&store, "deep/a", "now a file\n")]);
    let task = tree(&[file(&store, "deep/a/b/c.rs", "fn c() { 1 }\n")]);
    let (action, conflicts) = drift(&store, &no_leases, &base, &main, &task);
    let dir = RepoPath::new("deep/a").expect("repository path");
    assert!(!conflicts.is_empty(), "the merge collides");
    assert!(
        conflicts.iter().all(|path| path.nests_with(&dir)),
        "{conflicts:?}"
    );
    let both = ["deep/a", "deep/a/b/c.rs"];
    assert_eq!(action, Some(replan(&both, &both)));
}

#[test]
fn a_file_lease_holds_its_path_not_the_paths_below_it() {
    let scratch = Scratch::new("predict-drift-lease");
    let store = CasMerkleStore::open(scratch.join("cas")).expect("open");
    let base = base(&store);
    let core_dir = RepoPath::new("src/core").expect("repository path");
    let leases = BTreeSet::from([FileLockLease {
        path: LeasePath::File(core_dir),
        mode: LeaseMode::Exclusive,
    }]);
    // The directory `src/core` is on both sides and main edits a file in
    // it; the task changed nothing. The delta is that file alone, the
    // prediction is clean, and an exact lease on `src/core` is not hit.
    let main = store
        .apply_mutations(&base, &[file(&store, "src/core/lib.rs", "pub mod v2;\n")])
        .expect("main");
    assert_eq!(
        repo_paths(&store.changed_paths(&base, &main).expect("main's delta")),
        set(&["src/core/lib.rs"])
    );
    let (action, conflicts) = drift(&store, &leases, &base, &main, &base);
    assert!(conflicts.is_empty(), "{conflicts:?}");
    assert_eq!(action, None);
    // Main putting a file at `src/core` changes the leased path itself.
    let main = store
        .apply_mutations(&base, &[file(&store, "src/core", "now a file\n")])
        .expect("main");
    let (action, _) = drift(&store, &leases, &base, &main, &base);
    assert_eq!(action, Some(replan(&["src/core"], &["src/core"])));
}
