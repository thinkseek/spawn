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
    Canonical, FileLockLease, HandoffDraft, LeaseMode, LeasePath, RECORD_CAP, RepoPath, Sha256,
};
use spawn_core::id::CommitId;

use super::super::invariants::{Sources, added};
use super::super::seal::{CommitView, Entry, MAX_SEAL_BLOB_BYTES, SealRefusal, Sealing, seal};
use super::super::seal_git::{GitTree, feature_slice_at, fresh_draft, touched};
use super::super::stub::HANDOFF;
use super::context_files::Scratch;
use crate::sources::test_git as git;

const DRAFT: &[u8] = include_bytes!("../../../../spawn-core/testdata/context-v1/handoff-draft.ctx");

/// A deadline a test's git runs have all the time they need within.
fn soon() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

/// The tree of `commit` in `bare`, read within [`soon`].
fn tree_of<'a>(bare: &'a Path, commit: &str) -> GitTree<'a> {
    GitTree::new(bare, commit, None, soon())
}

/// One change a commit of [`history_of`] makes.
enum Step<'a> {
    /// A file written with these bytes.
    Wrote(&'a str, &'a [u8]),
    /// A file of the commit before made executable, its bytes unchanged.
    Chmod(&'a str),
}

/// A bare mirror of a history on `main`: each commit makes its steps over
/// the one before, the first a symlink `link` to `src` too. The mirror and
/// each commit, in order.
fn history_of(scratch: &Scratch, commits: &[&[Step<'_>]]) -> (PathBuf, Vec<String>) {
    let seed = scratch.0.join("seed");
    let seed_text = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_text]).expect("init");
    std::os::unix::fs::symlink("src", seed.join("link")).expect("a symlink");
    let mut heads = Vec::new();
    for steps in commits {
        for step in *steps {
            if let Step::Wrote(path, bytes) = step {
                let file = seed.join(path);
                std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
                std::fs::write(&file, bytes).expect("write");
            }
        }
        git(&["-C", &seed_text, "add", "-A"]).expect("add");
        // After the index holds them: the mode is the index's, not the
        // working tree's, so the blob stays the very one before.
        for step in *steps {
            if let Step::Chmod(path) = step {
                git(&["-C", &seed_text, "update-index", "--chmod=+x", *path]).expect("chmod");
            }
        }
        git(&[
            "-C",
            &seed_text,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            "seed",
        ])
        .expect("commit");
        heads.push(git(&["-C", &seed_text, "rev-parse", "HEAD"]).expect("a head"));
    }
    let bare = scratch.0.join("mirror.git");
    let bare_text = bare.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_text, &bare_text]).expect("a bare clone");
    (bare, heads)
}

/// [`history_of`] where every commit only writes files (path and bytes).
fn history(scratch: &Scratch, commits: &[&[(&str, &[u8])]]) -> (PathBuf, Vec<String>) {
    let steps: Vec<Vec<Step<'_>>> = commits
        .iter()
        .map(|files| {
            files
                .iter()
                .map(|&(path, bytes)| Step::Wrote(path, bytes))
                .collect()
        })
        .collect();
    let each: Vec<&[Step<'_>]> = steps.iter().map(Vec::as_slice).collect();
    history_of(scratch, &each)
}

/// A bare mirror of one commit holding `files` (path and bytes) and a
/// symlink `link` to `src`; the mirror and the commit.
fn mirror(scratch: &Scratch, files: &[(&str, &[u8])]) -> (PathBuf, String) {
    let (bare, mut heads) = history(scratch, &[files]);
    (bare, heads.pop().expect("a commit"))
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
    let tree = tree_of(&bare, &head);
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
    let absent = tree_of(&bare, &"0".repeat(40));
    assert!(absent.entry(&path("src/fix.rs")).is_err());
    // Nor a mirror that is none.
    let nowhere = Path::new("/nonexistent/spawn-mirror.git");
    assert!(tree_of(nowhere, &head).entry(&path("src")).is_err());
}

#[test]
fn a_draft_seals_against_a_git_tree_as_against_a_d6_one() {
    let scratch = Scratch::new("seal-git-seal");
    let prompts: &[u8] = b"// the stub\n";
    let (bare, head) = mirror(
        &scratch,
        &[("crates/spawn-cli/src/deliver/prompts.rs", prompts)],
    );
    let tree = tree_of(&bare, &head);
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
        std::fs::rename(bare, &kept).expect("kept");
        (kept, head)
    };
    let lacking = tree_of(&bare_two, &head_two);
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
    let tree = tree_of(&bare, &head);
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

/// A handoff is one written for this delivery: the draft its delivery's
/// base already held, left as it was though the work moved on, is refused;
/// one written anew is read and parsed; one over `RECORD_CAP` is refused
/// unread.
#[test]
fn a_handoff_is_one_written_for_this_delivery_within_its_cap() {
    let scratch = Scratch::new("seal-git-fresh");
    let oversized = vec![b'x'; RECORD_CAP + 1];
    let earlier: &[u8] = b"an earlier turn's draft";
    let (bare, heads) = history(
        &scratch,
        &[
            &[(HANDOFF, earlier), ("src/fix.rs", b"one\n")],
            &[("src/fix.rs", b"two\n")],
            &[(HANDOFF, DRAFT)],
            &[(HANDOFF, oversized.as_slice())],
        ],
    );
    let base_tree = tree_of(&bare, &heads[0]);
    let untouched = fresh_draft(&tree_of(&bare, &heads[1]), &base_tree).expect("read");
    assert!(
        matches!(&untouched, Err(why) if why.contains("afresh")),
        "{untouched:?}"
    );
    let written = fresh_draft(&tree_of(&bare, &heads[2]), &base_tree).expect("read");
    assert_eq!(
        written,
        Ok(HandoffDraft::decode(DRAFT).expect("the golden draft"))
    );
    let over = fresh_draft(&tree_of(&bare, &heads[3]), &base_tree).expect("read");
    assert!(
        matches!(&over, Err(why) if why.contains("over")),
        "{over:?}"
    );
    // On a base with no draft, the one in the head is fresh.
    let (bare_two, heads_two) = {
        let other = Scratch::new("seal-git-fresh-none");
        let (bare, heads) = history(&other, &[&[("README.md", b"r\n")], &[(HANDOFF, DRAFT)]]);
        let kept = scratch.0.join("none.git");
        std::fs::rename(bare, &kept).expect("kept");
        (kept, heads)
    };
    let first = fresh_draft(
        &tree_of(&bare_two, &heads_two[1]),
        &tree_of(&bare_two, &heads_two[0]),
    )
    .expect("read");
    assert!(first.is_ok(), "{first:?}");
}

/// A file past `MAX_SEAL_BLOB_BYTES` is told a leaf from the tree's
/// listings alone (an added file the invariants see), is never read whole,
/// and cited by a draft is refused as too large: the handoff's fault,
/// never a store error tried again.
#[test]
fn a_file_past_the_cap_is_told_a_leaf_unread_and_refused_as_cited() {
    let scratch = Scratch::new("seal-git-large");
    let big = vec![b'b'; MAX_SEAL_BLOB_BYTES + 1];
    let (bare, heads) = history(
        &scratch,
        &[
            &[("src/fix.rs", b"x\n")],
            &[("src/big.bin", big.as_slice())],
        ],
    );
    let before = tree_of(&bare, &heads[0]);
    let tree = tree_of(&bare, &heads[1]);
    let large = path("src/big.bin");
    assert!(tree.is_leaf(&large).expect("listed"));
    assert!(!before.is_leaf(&large).expect("listed"));
    let touched: BTreeSet<RepoPath> = [large.clone()].into();
    assert_eq!(added(&touched, &tree, &before).expect("told"), touched);
    let size = u64::try_from(big.len()).expect("a size");
    assert_eq!(
        tree.entry(&large).expect("listed"),
        Some(Entry::Oversized(size))
    );
    assert!(tree.read_file(&large).is_err(), "never read whole");
    let mut draft = HandoffDraft::decode(DRAFT).expect("the golden draft");
    draft.artifacts = vec![large.clone()];
    draft.facts.clear();
    let sealing = Sealing {
        task: 612,
        contract: draft.contract,
        commit: CommitId::new(heads[1].as_str()).expect("a commit"),
        touched,
    };
    assert_eq!(
        seal(draft, sealing, &tree),
        Err(SealRefusal::TooLarge { path: large, size })
    );
}

/// A handoff is told from its base's by the blob alone: the very draft of
/// an earlier turn, made executable and not rewritten, is still that
/// turn's and is refused.
#[test]
fn a_handoff_only_chmodded_is_still_the_turn_befores() {
    let scratch = Scratch::new("seal-git-chmod");
    let (bare, heads) = history_of(
        &scratch,
        &[
            &[Step::Wrote(HANDOFF, DRAFT)],
            &[Step::Chmod(HANDOFF), Step::Wrote("src/fix.rs", b"two\n")],
        ],
    );
    let base_tree = tree_of(&bare, &heads[0]);
    let turn = tree_of(&bare, &heads[1]);
    // The mode did change: the refusal is not for want of a change.
    assert_eq!(
        turn.read_file(&path(HANDOFF)).expect("read").as_deref(),
        Some(DRAFT)
    );
    let chmodded = fresh_draft(&turn, &base_tree).expect("read");
    assert!(
        matches!(&chmodded, Err(why) if why.contains("afresh")),
        "{chmodded:?}"
    );
}

/// Only the handoff itself is Spawn's own in a return: every other path a
/// commit holds under `.spawn/` is the task's work, counted among its
/// `touched` paths and answered for under its leases.
#[test]
fn a_committed_spawn_file_other_than_the_handoff_is_the_tasks_own() {
    let scratch = Scratch::new("seal-git-spawn-dir");
    let (bare, heads) = history(
        &scratch,
        &[
            &[("src/fix.rs", b"one\n")],
            &[
                ("src/fix.rs", b"two\n"),
                (HANDOFF, DRAFT),
                (".spawn/extra.txt", b"smuggled\n"),
            ],
        ],
    );
    let changed = touched(&bare, &heads[0], &heads[1], 1 << 20, soon())
        .expect("read")
        .expect("paths");
    assert_eq!(
        changed,
        [path("src/fix.rs"), path(".spawn/extra.txt")]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        "the handoff alone is Spawn's own"
    );
    // Under a contract leasing `src/` only, the smuggled file is a
    // violation its worker is told of.
    let mut held = super::stub::held(612, None);
    held.contract.leases = [FileLockLease {
        path: LeasePath::Dir(path("src")),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    held.contract.invariants = [spawn_core::coord::Invariant::LeasesRespected].into();
    let turn = tree_of(&bare, &heads[1]);
    let violations =
        super::super::invariants::check(&held.contract, &changed, &BTreeSet::new(), &turn);
    let [violation] = violations.as_slice() else {
        panic!("one violation: {violations:?}");
    };
    let told = violation.describe();
    assert!(told.contains(".spawn/extra.txt"), "{told}");
    assert!(!told.contains("src/fix.rs"), "{told}");
}

/// Every git run of a seal is bounded: a deadline already past is an error
/// (the collection tries again), and more changed paths than the cap it
/// reads under is refused to its worker, never read.
#[test]
fn a_git_read_past_its_deadline_errs_and_an_oversized_diff_is_refused() {
    let scratch = Scratch::new("seal-git-bounded");
    let (bare, heads) = history(
        &scratch,
        &[&[("src/fix.rs", b"one\n")], &[("src/fix.rs", b"two\n")]],
    );
    let gone = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("one second ago");
    let past = GitTree::new(&bare, &heads[1], None, gone);
    let read = past.entry(&path("src/fix.rs"));
    assert!(
        matches!(&read, Err(why) if why.contains("deadline")),
        "{read:?}"
    );
    let diffed = touched(&bare, &heads[0], &heads[1], 1 << 20, gone);
    assert!(
        matches!(&diffed, Err(why) if why.contains("deadline")),
        "{diffed:?}"
    );
    // Within a cap of one byte, the names of its changed paths are more
    // than a turn may hand back: refused, and the pass goes on.
    let over = touched(&bare, &heads[0], &heads[1], 1, soon()).expect("read");
    assert!(
        matches!(&over, Err(why) if why.contains("changes more paths")),
        "{over:?}"
    );
}
