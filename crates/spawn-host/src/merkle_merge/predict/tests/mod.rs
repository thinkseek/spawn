#![cfg(test)]

//! `predict_conflicts` against `merge_trees` over a corpus of three-way
//! merges built in the CAS: the merge-oracle scenarios (disjoint and
//! same-file edits, diff3, exact renames, binary files, modes, symlinks,
//! delete/modify, add/add) plus directory/file collisions, rename/rename
//! (1to2, 2to1), rename/add, `.gitattributes` drivers (union, custom,
//! binary), gitlinks and a mode conflict. Each case is predicted first and
//! the store's objects are compared before and after; then it is merged. A
//! damaged input fails the prediction and is left on disk. `drift` feeds
//! real diffs and predictions of directory/file collisions to `classify`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;

use spawn_cas::{Algo, Digest, TreeEntry, TreeEntryKind, TreeMutation, empty_tree_digest};

use super::predict_conflicts;
use crate::cas_merkle::{CasMerkleStore, D6StoreError};
use crate::merkle_merge::{ConflictKind, MergeOptions, MergeOutput, merge_three_way, merge_trees};
use crate::scratch::Scratch;

mod cases;
mod drift;

fn segments(path: &str) -> Vec<Vec<u8>> {
    path.split('/')
        .map(|name| name.as_bytes().to_vec())
        .collect()
}

/// Puts `bytes` as a `kind` leaf at `path`.
fn put(store: &CasMerkleStore, path: &str, kind: TreeEntryKind, bytes: &[u8]) -> TreeMutation {
    let (digest, size) = store.put_bytes_blob(bytes).expect("blob");
    TreeMutation::Upsert {
        path: segments(path),
        kind,
        id: digest.as_bytes(),
        size,
    }
}

fn file(store: &CasMerkleStore, path: &str, text: &str) -> TreeMutation {
    put(store, path, TreeEntryKind::File, text.as_bytes())
}

fn remove(path: &str) -> TreeMutation {
    TreeMutation::Remove {
        path: segments(path),
    }
}

/// A submodule at `path` whose 20-byte commit is `byte` repeated.
fn gitlink(path: &str, byte: u8) -> TreeMutation {
    let mut id = [0_u8; 32];
    id[..20].fill(byte);
    TreeMutation::Upsert {
        path: segments(path),
        kind: TreeEntryKind::Gitlink,
        id,
        size: 20,
    }
}

fn numbered(prefix: &str, lines: usize) -> String {
    let mut out = String::new();
    for n in 1..=lines {
        let _ = writeln!(out, "{prefix} line {n}");
    }
    out
}

/// Every object in the store.
fn objects(store: &CasMerkleStore) -> Vec<Digest> {
    let objects = store.cas().objects(Algo::Sha256).expect("objects");
    objects.into_iter().map(|object| object.digest).collect()
}

/// The tree every case starts from.
fn base(store: &CasMerkleStore) -> Digest {
    let gitattributes = "*.reg merge=spawn-registry\n*.log merge=union\n*.dat binary\n";
    let mutations = [
        file(store, ".gitattributes", gitattributes),
        file(store, "docs/guide.md", &numbered("guide", 30)),
        file(store, "src/core/lib.rs", &numbered("lib", 40)),
        file(store, "src/core/util.rs", &numbered("util", 20)),
        file(store, "src/conflict.rs", "fn value() -> i32 {\n    1\n}\n"),
        file(store, "src/moved_src.rs", "pub fn moved() -> u8 { 7 }\n"),
        file(store, "src/mod.rs", "pub fn moved() -> i32 { 1 }\n"),
        file(store, "src/split.rs", "pub fn split() {}\n"),
        file(store, "src/a.rs", "pub fn a() {}\n"),
        file(store, "src/b.rs", "pub fn b() {}\n"),
        file(store, "src/x.rs", "pub fn x() {}\n"),
        file(store, "deep/a/b/c.rs", "fn c() {}\n"),
        put(
            store,
            "assets.bin",
            TreeEntryKind::File,
            &[0, 1, 2, 3, 0, 255, 254, 0],
        ),
        put(
            store,
            "assets2.bin",
            TreeEntryKind::File,
            &[9, 0, 8, 0, 7, 0],
        ),
        file(
            store,
            "run.sh",
            "#!/bin/sh\necho one\necho two\necho three\n",
        ),
        file(store, "doomed.txt", &numbered("doomed", 5)),
        put(store, "link2", TreeEntryKind::Symlink, b"src/core/lib.rs"),
        file(store, "registry.reg", "a\nb\nc\n"),
        file(store, "notes.log", "one\n"),
        file(store, "table.dat", "x\ny\n"),
        gitlink("vendor/sub", 0x11),
        file(store, "untouched/n1/leaf.txt", "leaf\n"),
    ];
    store
        .apply_mutations(&empty_tree_digest(), &mutations)
        .expect("base")
}

#[test]
fn predictions_match_merge_trees_and_write_nothing() {
    let scratch = Scratch::new("predict-conflicts");
    let store = CasMerkleStore::open(scratch.join("cas")).expect("open");
    let base = base(&store);
    let options = MergeOptions::default();
    let mut conflicted = 0;
    for case in cases::all(&store) {
        let name = case.name;
        let main = store.apply_mutations(&base, &case.main).expect("main");
        let branch = store.apply_mutations(&base, &case.branch).expect("branch");
        let before = objects(&store);
        let predicted =
            predict_conflicts(&store, &base, &main, &branch, &options).expect("predict");
        let in_memory = merge_three_way(
            &store,
            &base,
            &main,
            &branch,
            &options,
            MergeOutput::Memory(HashMap::new()),
        )
        .expect("merge in memory");
        assert_eq!(
            objects(&store),
            before,
            "{name}: predicting wrote to the store"
        );

        let merged = merge_trees(&store, &base, &main, &branch, &options).expect("merge");
        assert_eq!(predicted, merged.conflicts, "{name}");
        assert_eq!(
            in_memory.tree, merged.tree,
            "{name}: one merge, two outputs"
        );
        let reported: Vec<(String, ConflictKind)> = merged
            .conflicts
            .iter()
            .map(|conflict| (conflict.path.shown(), conflict.kind.clone()))
            .collect();
        let pinned: Vec<(String, ConflictKind)> = case
            .conflicts
            .into_iter()
            .map(|(path, kind)| (path.to_string(), kind))
            .collect();
        assert_eq!(reported, pinned, "{name}");
        conflicted += usize::from(!predicted.is_empty());
    }
    assert!(conflicted >= 15, "the corpus conflicts {conflicted} times");
}

#[test]
fn trivial_merges_predict_nothing_and_read_nothing() {
    let scratch = Scratch::new("predict-trivial");
    let store = CasMerkleStore::open(scratch.join("cas")).expect("open");
    let base = base(&store);
    let edited = store
        .apply_mutations(&base, &[file(&store, "src/conflict.rs", "changed\n")])
        .expect("edit");
    // Digests no store holds: a trivial merge must not read a single tree.
    let absent = Digest::from_raw_sha256([0xab; 32]);
    let options = MergeOptions::default();
    for (b, m, r) in [
        (&base, &edited, &edited),
        (&base, &base, &edited),
        (&base, &edited, &base),
        (&absent, &absent, &absent),
    ] {
        let before = objects(&store);
        let predicted = predict_conflicts(&store, b, m, r, &options).expect("predict");
        assert!(predicted.is_empty(), "{predicted:?}");
        assert_eq!(objects(&store), before);
    }
}

/// What a damaged object holds instead of its bytes.
const DAMAGED: &[u8] = b"not the object this digest names";

/// The digest of the entry at `path` in the stored tree `tree`.
fn entry(store: &CasMerkleStore, tree: &Digest, path: &str) -> Digest {
    let mut digest = tree.clone();
    for name in path.split('/') {
        let node = store.read_tree_cached(&digest).expect("tree");
        digest = node
            .entries
            .iter()
            .find(|entry| entry.name == name.as_bytes())
            .and_then(TreeEntry::digest)
            .unwrap_or_else(|| panic!("no {path} in {tree}"));
    }
    digest
}

#[test]
fn a_damaged_input_fails_the_prediction_and_stays_on_disk() {
    let options = MergeOptions::default();
    // The main side's `.gitattributes` (read first, at the root), its `src/`
    // tree, and its side of the one file both sides changed.
    for target in [".gitattributes", "src", "src/conflict.rs"] {
        let scratch = Scratch::new("predict-damaged");
        let built = CasMerkleStore::open(scratch.join("cas")).expect("open");
        let base = base(&built);
        let edit = |value: &str| {
            let text = format!("fn value() -> i32 {{\n    {value}\n}}\n");
            built
                .apply_mutations(&base, &[file(&built, "src/conflict.rs", &text)])
                .expect("edit")
        };
        let (main, branch) = (edit("2"), edit("3"));
        let object = built.cas().object_path(&entry(&built, &main, target));
        fs::set_permissions(&object, fs::Permissions::from_mode(0o644)).expect("chmod");
        fs::write(&object, DAMAGED).expect("damage");
        let before = objects(&built);
        // A fresh store's tree cache is empty, so every tree is read from disk.
        let fresh = CasMerkleStore::open(scratch.join("cas")).expect("reopen");
        let error = predict_conflicts(&fresh, &base, &main, &branch, &options)
            .expect_err("a damaged input fails the prediction");
        assert!(
            matches!(&error, D6StoreError::Cas(cas) if cas.is_mismatch()),
            "{target}: {error:?}"
        );
        assert_eq!(fs::read(&object).expect("still there"), DAMAGED, "{target}");
        assert_eq!(
            objects(&fresh),
            before,
            "{target}: predicting changed the store"
        );
        // A merge reads as every ordinary read does: it removes the object.
        assert!(merge_trees(&fresh, &base, &main, &branch, &options).is_err());
        assert!(
            !object.exists(),
            "{target}: the merge kept a damaged object"
        );
    }
}
