#![cfg(test)]

//! Sealing over real D6 trees: a file is added where the base held no
//! leaf exactly at its path (a directory, or a path below a symlink), so
//! the registry check sees it; and a task's touched paths, measured from
//! the main a `base_merged` merge took in, keep the work of its earlier
//! turns, which a diff from the merge itself would hide.

use std::collections::BTreeSet;

use spawn_cas::{Digest, TreeEntryKind, TreeMutation, empty_tree_digest};
use spawn_core::coord::{Invariant, RepoPath};
use spawn_host::CasMerkleStore;

use super::super::invariants::{REGISTRY, Violation, added, check};
use super::super::seal::{CommitView, Entry};
use super::super::seal_d6::{D6Tree, main_parent};
use super::context_files::Scratch;

fn segments(path: &str) -> Vec<Vec<u8>> {
    path.split('/')
        .map(|name| name.as_bytes().to_vec())
        .collect()
}

/// `bytes` as a `kind` leaf at `path`.
fn put(cas: &CasMerkleStore, path: &str, kind: TreeEntryKind, bytes: &[u8]) -> TreeMutation {
    let (digest, size) = cas.put_bytes_blob(bytes).expect("a blob");
    TreeMutation::Upsert {
        path: segments(path),
        kind,
        id: digest.as_bytes(),
        size,
    }
}

fn file(cas: &CasMerkleStore, path: &str, text: &str) -> TreeMutation {
    put(cas, path, TreeEntryKind::File, text.as_bytes())
}

fn tree(cas: &CasMerkleStore, from: &Digest, changes: &[TreeMutation]) -> Digest {
    cas.apply_mutations(from, changes).expect("a tree")
}

fn paths(list: &[&str]) -> BTreeSet<RepoPath> {
    list.iter()
        .map(|path| RepoPath::new(*path).expect("a path"))
        .collect()
}

#[test]
fn a_file_where_the_base_held_a_directory_or_a_symlink_is_added() {
    let scratch = Scratch::new("d6-added");
    let cas = CasMerkleStore::open(scratch.0.join("cas")).expect("a store");
    let empty = empty_tree_digest();
    let base = tree(
        &cas,
        &empty,
        &[
            file(&cas, "kept.rs", "kept\n"),
            put(&cas, "linked", TreeEntryKind::Symlink, b"elsewhere"),
            file(&cas, "dir/inner.rs", "inner\n"),
        ],
    );
    let head = tree(
        &cas,
        &empty,
        &[
            file(&cas, "kept.rs", "kept, changed\n"),
            file(&cas, "linked/new.rs", "below what was a symlink\n"),
            file(&cas, "dir", "a file where a directory was\n"),
        ],
    );
    let (base, head) = (D6Tree::of_root(&cas, base), D6Tree::of_root(&cas, head));
    let touched = base.touched(&head).expect("the diff");
    assert_eq!(
        base.entry(&RepoPath::new("linked/new.rs").expect("a path")),
        Ok(Some(Entry::ThroughSymlink))
    );
    assert_eq!(
        base.entry(&RepoPath::new("dir").expect("a path")),
        Ok(Some(Entry::Directory))
    );
    assert_eq!(
        added(&touched, &head, &base),
        Ok(paths(&["dir", "linked/new.rs"])),
        "a changed file is not added; a file where no leaf was, is"
    );
}

#[test]
fn a_task_measured_from_the_main_its_merge_took_in_keeps_its_earlier_turns() {
    let scratch = Scratch::new("d6-merged");
    let cas = CasMerkleStore::open(scratch.0.join("cas")).expect("a store");
    let base = tree(
        &cas,
        &empty_tree_digest(),
        &[
            file(&cas, "lib.rs", "lib\n"),
            file(&cas, "main.rs", "main 1\n"),
        ],
    );
    // Turn one edits task.rs; main moves main.rs; the merge carries both;
    // turn two adds other.rs.
    let main = tree(&cas, &base, &[file(&cas, "main.rs", "main 2\n")]);
    let merge = tree(&cas, &main, &[file(&cas, "task.rs", "turn one\n")]);
    let turn_two = tree(&cas, &merge, &[file(&cas, "other.rs", "turn two\n")]);
    let head = D6Tree::of_root(&cas, turn_two);
    assert_eq!(
        D6Tree::of_root(&cas, main).touched(&head),
        Ok(paths(&["other.rs", "task.rs"])),
        "from the main the merge took in: both turns' work"
    );
    assert_eq!(
        D6Tree::of_root(&cas, merge).touched(&head),
        Ok(paths(&["other.rs"])),
        "from the merge itself, turn one's edit would be hidden"
    );
}

#[test]
fn a_merge_is_measured_from_its_second_parent_and_one_parent_is_refused() {
    let parents =
        |list: &[&str]| -> Vec<String> { list.iter().map(|p| (*p).to_string()).collect() };
    let two = parents(&["branch", "main"]);
    assert_eq!(main_parent("m", &two), Ok("main"));
    assert!(main_parent("m", &parents(&["only"])).is_err());
    assert!(main_parent("m", &[]).is_err());
}

/// A registry naming `file` under one feature, with the default
/// boundary: what the check parses when it can read one.
fn registry(file: &str) -> String {
    serde_json::json!({
        "schema_version": 1,
        "initiative_id": "spawn",
        "boundary": spawn_core::feature_coverage::BoundaryPolicy::default_spawn_boundary(),
        "features": [{
            "id": "cap-x", "title": "X", "kind": "capability", "summary": "x",
            "files": [file],
        }],
    })
    .to_string()
}

/// The D6 side reads a registry within the cap a seal reads, as the git
/// side does, and tells what the tree holds apart from what the store
/// lost: one over that cap refuses the return and tells its worker
/// (nothing of it read), while a blob the store does not hold, where the
/// tree holds a regular-file entry, is the host's own error and no answer
/// about the return at all.
#[test]
fn a_d6_registry_over_the_cap_refuses_and_one_gone_from_the_store_errs() {
    let scratch = Scratch::new("d6-registry");
    let cas = CasMerkleStore::open(scratch.0.join("cas")).expect("a store");
    let empty = empty_tree_digest();
    let base = tree(&cas, &empty, &[file(&cas, "src/kept.rs", "kept\n")]);
    let fix = file(&cas, "src/fix.rs", "pub fn fixed() {}\n");
    // One byte over `MAX_SEAL_BLOB_BYTES`: its own entry says so.
    let huge = "x".repeat(4 * 1024 * 1024 + 1);
    let over = tree(
        &cas,
        &base,
        &[fix.clone(), file(&cas, REGISTRY, huge.as_str())],
    );
    // A regular-file entry naming a blob this store never held.
    let lost = tree(
        &cas,
        &base,
        &[
            fix.clone(),
            TreeMutation::Upsert {
                path: segments(REGISTRY),
                kind: TreeEntryKind::File,
                id: [7u8; 32],
                size: 64,
            },
        ],
    );
    let covers = tree(
        &cas,
        &base,
        &[fix, file(&cas, REGISTRY, registry("src/fix.rs").as_str())],
    );
    let mut held = super::stub::held(612, None);
    held.contract.invariants = [Invariant::RegistryCoversFiles].into();
    let touched = paths(&["src/fix.rs"]);
    let refused = check(
        &held.contract,
        &touched,
        &touched,
        &D6Tree::of_root(&cas, over),
    )
    .expect("checked");
    assert!(
        matches!(refused.as_slice(), [Violation::RegistryUnreadable { why }] if why.contains("over the")),
        "{refused:?}"
    );
    let gone = check(
        &held.contract,
        &touched,
        &touched,
        &D6Tree::of_root(&cas, lost),
    );
    assert!(
        matches!(&gone, Err(why) if why.contains("holds no")),
        "{gone:?}"
    );
    // Not vacuous: a registry within the cap is read and parsed through
    // the very same path.
    assert!(
        check(
            &held.contract,
            &touched,
            &touched,
            &D6Tree::of_root(&cas, covers)
        )
        .expect("checked")
        .is_empty()
    );
}
