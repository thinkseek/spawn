//! Regression tests for the bounded depth of D6 Merkle tree diffs.

use spawn_cas::{Digest, MAX_TREE_DEPTH, OnDamage, Tree, TreeEntry, TreeEntryKind};

use super::compute_d6_merkle_changes;
use crate::test_scratch::TestScratch;

fn nested_tree(cas: &spawn_host::CasMerkleStore, dirs: usize) -> (Digest, Digest) {
    let (blob, size) = cas.put_bytes_blob(b"leaf").unwrap();
    let leaf = Tree::from_entries(vec![TreeEntry {
        kind: TreeEntryKind::File,
        name: b"f".to_vec(),
        id: blob.as_bytes(),
        size,
    }])
    .unwrap();
    let mut digest = cas.put_tree_cached(&leaf).unwrap();
    for _ in 0..dirs {
        let tree = Tree::from_entries(vec![TreeEntry {
            kind: TreeEntryKind::Dir,
            name: b"d".to_vec(),
            id: digest.as_bytes(),
            size: 0,
        }])
        .unwrap();
        digest = cas.put_tree_cached(&tree).unwrap();
    }
    let empty = cas.put_tree_cached(&Tree::default()).unwrap();
    (digest, empty)
}

#[test]
fn diff_trees_fails_closed_beyond_max_tree_depth() {
    let dir = TestScratch::new("keys-depth", "deep");
    let cas = spawn_host::CasMerkleStore::open(dir.0.join("cas")).unwrap();
    let (deep, empty) = nested_tree(&cas, MAX_TREE_DEPTH + 2);
    cas.read_tree_cached_with(&deep, OnDamage::Keep).unwrap();
    let err = compute_d6_merkle_changes(&cas, &deep.to_string(), &empty.to_string())
        .expect_err("depth beyond MAX_TREE_DEPTH must fail closed");
    assert!(err.contains("depth") && err.contains("maximum"), "{err}");
}

#[test]
fn diff_trees_accepts_tree_at_max_depth() {
    let dir = TestScratch::new("keys-depth-ok", "deep-ok");
    let cas = spawn_host::CasMerkleStore::open(dir.0.join("cas")).unwrap();
    let (deep, empty) = nested_tree(&cas, MAX_TREE_DEPTH);
    let changes = compute_d6_merkle_changes(&cas, &deep.to_string(), &empty.to_string())
        .expect("depth at bound is accepted");
    assert_eq!(changes.len(), 1, "{changes:?}");
}
