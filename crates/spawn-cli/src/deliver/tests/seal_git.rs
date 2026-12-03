#![cfg(test)]

//! The git-backed tree a remote agent's handoff is sealed against (Phase
//! 2A): a commit of a bare mirror read as `D6Tree` reads a D6 one. A file
//! is its blob, by the sha256 of the bytes git hands out (and only a blob
//! read so verifies); a directory, a symlink and a path below a symlink are
//! told apart; a path the tree does not hold, or below a file, is none. A
//! draft seals against it exactly as against a D6 tree, and the registry
//! of a commit gives the feature-map slice its leases fall in.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use spawn_core::coord::{
    Canonical, FileLockLease, HandoffDraft, LeaseMode, LeasePath, RepoPath, Sha256,
};
use spawn_core::id::CommitId;

use super::super::invariants::Sources;
use super::super::seal::{CommitView, Entry, Sealing, seal};
use super::super::seal_git::{GitTree, feature_slice_at};
use super::context_files::Scratch;
use crate::sources::test_git as git;

const DRAFT: &[u8] = include_bytes!("../../../../spawn-core/testdata/context-v1/handoff-draft.ctx");

/// A bare mirror of one commit holding `files` (path and bytes) and a
/// symlink `link` to `src`; the mirror and the commit.
fn mirror(scratch: &Scratch, files: &[(&str, &[u8])]) -> (PathBuf, String) {
    let seed = scratch.0.join("seed");
    let seed_text = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_text]).expect("init");
    for (path, bytes) in files {
        let file = seed.join(path);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(&file, bytes).expect("write");
    }
    std::os::unix::fs::symlink("src", seed.join("link")).expect("a symlink");
    git(&["-C", &seed_text, "add", "-A"]).expect("add");
    git(&[
        "-C",
        &seed_text,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "--no-gpg-sign",
        "-qm",
        "seed",
    ])
    .expect("commit");
    let head = git(&["-C", &seed_text, "rev-parse", "HEAD"]).expect("a head");
    let bare = scratch.0.join("mirror.git");
    let bare_text = bare.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_text, &bare_text]).expect("a bare clone");
    (bare, head)
}

fn path(text: &str) -> RepoPath {
    RepoPath::new(text).expect("a path")
}

#[test]
fn a_commit_of_a_mirror_reads_as_a_tree_of_files_directories_and_links() {
    let scratch = Scratch::new("seal-git-tree");
    let source: &[u8] = b"pub fn fixed() {}\n";
    let (bare, head) = mirror(
        &scratch,
        &[("src/fix.rs", source), ("docs/notes.md", b"notes\n")],
    );
    let tree = GitTree::new(&bare, &head, None);
    let Some(Entry::Blob(blob)) = tree.entry(&path("src/fix.rs")).expect("read") else {
        panic!("a file is its blob");
    };
    assert_eq!(blob, Sha256::of(source), "the sha256 of its bytes");
    assert!(tree.blob_verifies(&blob).expect("verified"));
    assert!(
        !tree
            .blob_verifies(&Sha256::of(b"never read"))
            .expect("read"),
        "only a blob read through the tree verifies"
    );
    assert_eq!(
        tree.read_file(&path("src/fix.rs")).expect("read"),
        Some(source.to_vec())
    );
    for (at, expected) in [
        ("src", Some(Entry::Directory)),
        ("link", Some(Entry::Symlink)),
        ("link/fix.rs", Some(Entry::ThroughSymlink)),
        ("src/fix.rs/below", None),
        ("missing.rs", None),
        ("src/missing.rs", None),
    ] {
        assert_eq!(tree.entry(&path(at)).expect("read"), expected, "{at}");
    }
    assert!(
        tree.read_file(&path("src")).is_err(),
        "a directory is no file"
    );
    // No registry in the commit: none, and no protected list without a store.
    assert_eq!(tree.registry().expect("read"), None);
    assert_eq!(tree.object(&blob).expect("read"), None);
    // A commit the mirror does not hold is an error, never a missing path.
    let absent = GitTree::new(&bare, &"0".repeat(40), None);
    assert!(absent.entry(&path("src/fix.rs")).is_err());
    // Nor a mirror that is none.
    let nowhere = Path::new("/nonexistent/spawn-mirror.git");
    assert!(
        GitTree::new(nowhere, &head, None)
            .entry(&path("src"))
            .is_err()
    );
}

#[test]
fn a_draft_seals_against_a_git_tree_as_against_a_d6_one() {
    let scratch = Scratch::new("seal-git-seal");
    let prompts: &[u8] = b"// the stub\n";
    let (bare, head) = mirror(
        &scratch,
        &[("crates/spawn-cli/src/deliver/prompts.rs", prompts)],
    );
    let tree = GitTree::new(&bare, &head, None);
    let draft = HandoffDraft::decode(DRAFT).expect("the golden draft");
    let contract = draft.contract;
    let touched: BTreeSet<RepoPath> = [path("crates/spawn-cli/src/deliver/prompts.rs")].into();
    let sealing = Sealing {
        task: 612,
        contract,
        commit: CommitId::new(head.as_str()).expect("a commit"),
        touched: touched.clone(),
    };
    let (packet, digest) = seal(draft, sealing, &tree).expect("sealed");
    assert_eq!(digest, packet.digest().expect("a digest"));
    assert_eq!(packet.commit.as_str(), head);
    assert_eq!(packet.touched, touched);
    let [artifact] = packet.artifacts.as_slice() else {
        panic!("one artifact: {:?}", packet.artifacts);
    };
    assert_eq!(artifact.blob, Sha256::of(prompts));
    // A path the commit lacks is refused, not sealed.
    let (bare_two, head_two) = {
        let other = Scratch::new("seal-git-seal-missing");
        let (bare, head) = mirror(&other, &[("README.md", b"r\n")]);
        let kept = scratch.0.join("missing.git");
        std::fs::rename(&bare, &kept).expect("kept");
        (kept, head)
    };
    let lacking = GitTree::new(&bare_two, &head_two, None);
    let draft = HandoffDraft::decode(DRAFT).expect("the golden draft");
    let sealing = Sealing {
        task: 612,
        contract,
        commit: CommitId::new(head_two.as_str()).expect("a commit"),
        touched,
    };
    assert!(seal(draft, sealing, &lacking).is_err());
}

#[test]
fn the_registry_of_a_commit_gives_the_slice_its_leases_fall_in() {
    let scratch = Scratch::new("seal-git-slice");
    let registry = serde_json::json!({
        "schema_version": 1,
        "features": [
            {"id": "deliver", "title": "Delivery", "kind": "capability", "summary": "s",
             "files": ["src/fix.rs"]},
            {"id": "web", "title": "Web", "kind": "domain", "summary": "w",
             "files": ["web/app.ts"]},
        ]
    })
    .to_string();
    let (bare, head) = mirror(
        &scratch,
        &[
            ("docs/feature-map/registry.json", registry.as_bytes()),
            ("src/fix.rs", b"x\n"),
        ],
    );
    let deadline = || Instant::now() + Duration::from_secs(30);
    let leases: BTreeSet<FileLockLease> = [FileLockLease {
        path: LeasePath::Dir(path("src")),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    let slice = feature_slice_at(&bare, &head, &leases, deadline()).expect("a slice");
    let parsed: serde_json::Value = serde_json::from_slice(&slice.bytes).expect("JSON");
    assert_eq!(parsed["features"][0]["id"], "deliver");
    assert_eq!(parsed["features"].as_array().map(Vec::len), Some(1));
    let tree = GitTree::new(&bare, &head, None);
    assert_eq!(
        tree.registry().expect("read").as_deref(),
        Some(registry.as_bytes())
    );
    let unleased: BTreeSet<FileLockLease> = [FileLockLease {
        path: LeasePath::Dir(path("docs/other")),
        mode: LeaseMode::Shared,
    }]
    .into();
    assert_eq!(feature_slice_at(&bare, &head, &unleased, deadline()), None);
}
