//! Regression tests for the bounded depth of workspace directory scanning.

use super::{CasMerkleStore, MAX_TREE_DEPTH, TrackedSetPolicy};
use crate::Scratch;

#[test]
fn workspace_scan_fails_closed_beyond_max_tree_depth() {
    let scratch = Scratch::new("cas-merkle-walk-depth");
    let ws = scratch.join("ws");
    let mut dir = ws.clone();
    for _ in 0..=(MAX_TREE_DEPTH + 1) {
        dir = dir.join("d");
    }
    std::fs::create_dir_all(&dir).expect("deep tree");
    let store = CasMerkleStore::open(scratch.join("cas")).expect("open cas");
    let err = store
        .scan_workspace_tree(&ws, &TrackedSetPolicy::default())
        .expect_err("depth beyond MAX_TREE_DEPTH must fail closed");
    assert!(
        err.to_string().contains("depth exceeds"),
        "unexpected error: {err}"
    );
}

#[test]
fn workspace_scan_accepts_tree_at_max_depth() {
    let scratch = Scratch::new("cas-merkle-walk-depth-ok");
    let ws = scratch.join("ws");
    let mut dir = ws.clone();
    for _ in 0..MAX_TREE_DEPTH {
        dir = dir.join("d");
    }
    std::fs::create_dir_all(&dir).expect("deep tree");
    std::fs::write(dir.join("leaf.txt"), "ok").expect("leaf");
    let store = CasMerkleStore::open(scratch.join("cas")).expect("open cas");
    let entries = store
        .scan_workspace_tree(&ws, &TrackedSetPolicy::default())
        .expect("depth at bound is accepted");
    assert_eq!(entries.len(), 1, "{entries:?}");
}
