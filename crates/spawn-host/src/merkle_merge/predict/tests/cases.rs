#![cfg(test)]

//! The merge corpus: what main and the branch each do to the shared base
//! ([`base`](super::base)), and the conflicts the merge reports, pinned.

use spawn_cas::{TreeEntryKind, TreeMutation};

use super::{file, gitlink, numbered, put, remove};
use crate::cas_merkle::CasMerkleStore;
use crate::merkle_merge::ConflictKind;

/// Every case, in the order they are merged.
pub(super) fn all(store: &CasMerkleStore) -> Vec<Case> {
    [edits, structure, renames, attributes]
        .into_iter()
        .flat_map(|cases| cases(store))
        .collect()
}

/// One merge: what main and the branch each do to the base, and the
/// conflicts (path, kind) the merge reports, pinned.
pub(super) struct Case {
    pub(super) name: &'static str,
    pub(super) main: Vec<TreeMutation>,
    pub(super) branch: Vec<TreeMutation>,
    pub(super) conflicts: Vec<(&'static str, ConflictKind)>,
}

fn case(
    name: &'static str,
    main: Vec<TreeMutation>,
    branch: Vec<TreeMutation>,
    conflicts: Vec<(&'static str, ConflictKind)>,
) -> Case {
    Case {
        name,
        main,
        branch,
        conflicts,
    }
}

const MOVED: &str = "pub fn moved() -> i32 { 1 }\n";

/// Edits of one path at a time: text, binary, mode, symlink, gitlink.
fn edits(store: &CasMerkleStore) -> Vec<Case> {
    let lib = numbered("lib", 40);
    let shell = "#!/bin/sh\necho one\necho two\necho three\n";
    vec![
        case(
            "disjoint",
            vec![file(store, "docs/guide.md", &numbered("guide v2", 30))],
            vec![file(store, "src/core/util.rs", &numbered("util v2", 20))],
            vec![],
        ),
        case(
            "same file, far apart",
            vec![file(
                store,
                "src/core/lib.rs",
                &lib.replace("lib line 3\n", "lib 3 main\n"),
            )],
            vec![file(
                store,
                "src/core/lib.rs",
                &lib.replace("lib line 35\n", "lib 35 b\n"),
            )],
            vec![],
        ),
        case(
            "diff3",
            vec![file(
                store,
                "src/conflict.rs",
                "fn value() -> i32 {\n    2\n}\n",
            )],
            vec![file(
                store,
                "src/conflict.rs",
                "fn value() -> i32 {\n    3\n}\n",
            )],
            vec![("src/conflict.rs", ConflictKind::Content)],
        ),
        case(
            "a conflict deep in the tree",
            vec![file(store, "deep/a/b/c.rs", "fn c() { 1 }\n")],
            vec![file(store, "deep/a/b/c.rs", "fn c() { 2 }\n")],
            vec![("deep/a/b/c.rs", ConflictKind::Content)],
        ),
        case(
            "binary on one side",
            vec![put(
                store,
                "assets.bin",
                TreeEntryKind::File,
                &[0, 9, 9, 9, 0, 1],
            )],
            vec![file(store, "src/core/util.rs", &numbered("util v3", 20))],
            vec![],
        ),
        case(
            "binary on both sides",
            vec![put(
                store,
                "assets2.bin",
                TreeEntryKind::File,
                &[1, 0, 1, 0],
            )],
            vec![put(
                store,
                "assets2.bin",
                TreeEntryKind::File,
                &[2, 0, 2, 0, 2],
            )],
            vec![("assets2.bin", ConflictKind::Binary)],
        ),
        case(
            "mode on one side, content on the other",
            vec![put(
                store,
                "run.sh",
                TreeEntryKind::Executable,
                shell.as_bytes(),
            )],
            vec![file(store, "run.sh", &shell.replace("three", "THREE"))],
            vec![],
        ),
        case(
            "symlink retargeted on both sides",
            vec![put(store, "link2", TreeEntryKind::Symlink, b"side-target")],
            vec![put(store, "link2", TreeEntryKind::Symlink, b"main-target")],
            vec![("link2", ConflictKind::Symlink)],
        ),
        case(
            "a gitlink moved on both sides",
            vec![gitlink("vendor/sub", 0x22)],
            vec![gitlink("vendor/sub", 0x33)],
            vec![("vendor/sub", ConflictKind::Gitlink)],
        ),
    ]
}

/// Adds, deletes, renames and collisions.
fn structure(store: &CasMerkleStore) -> Vec<Case> {
    vec![
        case(
            "delete against modify",
            vec![remove("doomed.txt")],
            vec![file(store, "doomed.txt", &numbered("doomed v2", 5))],
            vec![("doomed.txt", ConflictKind::ModifyDelete)],
        ),
        case(
            "a directory deleted against an edit inside it",
            vec![remove("docs")],
            vec![file(store, "docs/guide.md", &numbered("guide v3", 30))],
            vec![("docs/guide.md", ConflictKind::ModifyDelete)],
        ),
        case(
            "the same add on both sides",
            vec![
                file(store, "src/shared.rs", "pub const SHARED: u8 = 1;\n"),
                file(store, "docs/guide.md", &numbered("guide v2", 30)),
            ],
            vec![file(store, "src/shared.rs", "pub const SHARED: u8 = 1;\n")],
            vec![],
        ),
        case(
            "different adds at one path",
            vec![file(store, "src/new.rs", "a\n")],
            vec![file(store, "src/new.rs", "b\n")],
            vec![("src/new.rs", ConflictKind::AddAdd)],
        ),
        case(
            "one file added with two modes",
            vec![put(store, "tool.sh", TreeEntryKind::Executable, b"echo\n")],
            vec![put(store, "tool.sh", TreeEntryKind::File, b"echo\n")],
            vec![("tool.sh", ConflictKind::ModeConflict)],
        ),
        case(
            "file against directory",
            vec![file(store, "node", "x\n")],
            vec![file(store, "node/x", "y\n")],
            vec![("node", ConflictKind::DirectoryFile)],
        ),
    ]
}

/// Exact renames: clean, against a modify, against each other, onto an add.
fn renames(store: &CasMerkleStore) -> Vec<Case> {
    vec![
        case(
            "exact rename, unrelated add",
            vec![
                remove("src/moved_src.rs"),
                file(store, "src/core/moved.rs", "pub fn moved() -> u8 { 7 }\n"),
            ],
            vec![file(store, "docs/notes.md", "notes\n")],
            vec![],
        ),
        case(
            "exact rename against a modify",
            vec![remove("src/mod.rs"), file(store, "src/renamed.rs", MOVED)],
            vec![file(store, "src/mod.rs", "pub fn moved() -> i32 { 42 }\n")],
            vec![],
        ),
        case(
            "rename/rename 1to2",
            vec![
                remove("src/split.rs"),
                file(store, "src/split_main.rs", "pub fn split() {}\n"),
            ],
            vec![
                remove("src/split.rs"),
                file(store, "src/split_side.rs", "pub fn split() {}\n"),
            ],
            vec![("src/split.rs", ConflictKind::RenameRename)],
        ),
        case(
            "rename/rename 2to1",
            vec![
                remove("src/a.rs"),
                file(store, "src/c.rs", "pub fn a() {}\n"),
            ],
            vec![
                remove("src/b.rs"),
                file(store, "src/c.rs", "pub fn b() {}\n"),
            ],
            vec![
                ("src/c.rs", ConflictKind::AddAdd),
                ("src/c.rs", ConflictKind::RenameRename),
            ],
        ),
        case(
            "rename onto an add",
            vec![
                remove("src/x.rs"),
                file(store, "src/y.rs", "pub fn x() {}\n"),
            ],
            vec![file(store, "src/y.rs", "pub fn y() {}\n")],
            vec![("src/y.rs", ConflictKind::RenameAdd)],
        ),
        case(
            "several at once, a rename resolved",
            vec![
                file(store, "src/conflict.rs", "fn value() -> i32 {\n    2\n}\n"),
                remove("src/mod.rs"),
                file(store, "src/renamed.rs", MOVED),
                put(store, "assets2.bin", TreeEntryKind::File, &[1, 0, 1, 0]),
                put(store, "tool.sh", TreeEntryKind::Executable, b"echo\n"),
            ],
            vec![
                file(store, "src/conflict.rs", "fn value() -> i32 {\n    3\n}\n"),
                file(store, "src/mod.rs", "pub fn moved() -> i32 { 42 }\n"),
                put(store, "assets2.bin", TreeEntryKind::File, &[2, 0, 2, 0, 2]),
                put(store, "tool.sh", TreeEntryKind::File, b"echo\n"),
            ],
            vec![
                ("assets2.bin", ConflictKind::Binary),
                ("src/conflict.rs", ConflictKind::Content),
                ("tool.sh", ConflictKind::ModeConflict),
            ],
        ),
    ]
}

/// `.gitattributes` merge drivers: union, a custom driver, `binary`.
fn attributes(store: &CasMerkleStore) -> Vec<Case> {
    vec![
        case(
            "merge=union",
            vec![file(store, "notes.log", "one\nmain\n")],
            vec![file(store, "notes.log", "one\nbranch\n")],
            vec![],
        ),
        case(
            "a custom merge driver",
            vec![file(store, "registry.reg", "a\nb\nc\nmain\n")],
            vec![file(store, "registry.reg", "a\nb\nc\nbranch\n")],
            vec![(
                "registry.reg",
                ConflictKind::UnsupportedMergeDriver("spawn-registry".to_string()),
            )],
        ),
        case(
            "the binary attribute",
            vec![file(store, "table.dat", "x\ny\nmain\n")],
            vec![file(store, "table.dat", "x\ny\nbranch\n")],
            vec![("table.dat", ConflictKind::Binary)],
        ),
    ]
}
