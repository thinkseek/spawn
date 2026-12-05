#![cfg(test)]

//! The git-backed tree a remote agent's handoff is sealed against (Phase
//! 2A): a commit of a bare mirror read as `D6Tree` reads a D6 one. A file
//! is its blob, by the sha256 of the bytes git hands out (and only a blob
//! read so verifies); a directory, a symlink and a path below a symlink are
//! told apart; a path the tree does not hold, or below a file, is none. A
//! draft seals against it exactly as against a D6 tree, and the registry
//! of a commit gives the feature-map slice its leases fall in.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use spawn_core::coord::{
    Canonical, FileLockLease, HandoffDraft, Invariant, LeaseMode, LeasePath, RECORD_CAP, RepoPath,
    Sha256,
};
use spawn_core::id::CommitId;

use super::super::invariants::{REGISTRY, RegistryFile, Sources, Violation, added, check};
use super::super::seal::{CommitView, Entry, MAX_SEAL_BLOB_BYTES, SealRefusal, Sealing, seal};
use super::super::seal_git::{
    Changes, ContextAccess, GitTree, changes, feature_slice_at, fresh_draft, holds_commit,
    is_ancestor, piped, touched,
};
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
    GitTree::new(bare, commit, ContextAccess::Absent, soon())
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
    // No registry in the commit: what the commit holds there is its
    // worker's own, never the host's error. No protected list, either,
    // where no store is.
    let unread = tree.registry().expect("read");
    assert!(
        matches!(&unread, RegistryFile::Unreadable(why) if why.contains("holds no")),
        "{unread:?}"
    );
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
        tree.registry().expect("read"),
        RegistryFile::Bytes(registry.as_bytes().to_vec())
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
    let changed = touched(&bare, None, &heads[0], &heads[1], 1 << 20, soon())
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
    held.contract.invariants = [Invariant::LeasesRespected {}].into();
    let turn = tree_of(&bare, &heads[1]);
    let violations = check(&held.contract, &changed, &BTreeSet::new(), &turn).expect("checked");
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
    let past = GitTree::new(&bare, &heads[1], ContextAccess::Absent, gone);
    let read = past.entry(&path("src/fix.rs"));
    assert!(
        matches!(&read, Err(why) if why.contains("deadline")),
        "{read:?}"
    );
    let diffed = touched(&bare, None, &heads[0], &heads[1], 1 << 20, gone);
    assert!(
        matches!(&diffed, Err(why) if why.contains("deadline")),
        "{diffed:?}"
    );
    // Within a cap of one byte, the names of its changed paths are more
    // than a turn may hand back: refused, and the pass goes on.
    let over = touched(&bare, None, &heads[0], &heads[1], 1, soon()).expect("read");
    assert!(
        matches!(&over, Err(why) if why.contains("changes more paths")),
        "{over:?}"
    );
}
/// A branched history in one bare mirror, as a resident's work really
/// runs: `main_0`, a branch tip `E` ahead of it (`earlier.rs`), the
/// worker's `W1` on that tip (`work.rs`), a `main` that moved since
/// (`main_moved.rs`), the controller's merge `M` of both, the worker's
/// `W2` on it (`more.rs`), and a `W3` that writes over both sides' own
/// files.
struct Branched {
    bare: PathBuf,
    main_0: String,
    tip: String,
    work_one: String,
    main_later: String,
    merged: String,
    work_two: String,
    wrote_over: String,
}

/// [`Branched`] built with real git in `scratch`.
fn branched(scratch: &Scratch) -> Branched {
    let seed = scratch.0.join("seed");
    let seed_text = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_text]).expect("init");
    let wrote = |name: &str, bytes: &[u8]| {
        let file = seed.join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(&file, bytes).expect("write");
    };
    let run = |arguments: &[&str]| {
        let mut all = vec!["-C", seed_text.as_str()];
        all.extend_from_slice(arguments);
        git(&all).expect("git")
    };
    let commit = |message: &str| {
        run(&["add", "-A"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            message,
        ]);
        run(&["rev-parse", "HEAD"])
    };
    wrote("src/base.rs", b"the base\n");
    let main_0 = commit("main 0");
    run(&["checkout", "-q", "-b", "task"]);
    wrote("src/earlier.rs", b"the branch tip's own\n");
    let tip = commit("the resident's branch tip");
    wrote("src/work.rs", b"the first turn\n");
    let work_one = commit("W1");
    run(&["checkout", "-q", "main"]);
    wrote("src/main_moved.rs", b"main moved since\n");
    let main_later = commit("main 1");
    run(&["checkout", "-q", "task"]);
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "merge",
        "--no-ff",
        "--no-edit",
        "--no-gpg-sign",
        "-q",
        "main",
    ]);
    let merged = run(&["rev-parse", "HEAD"]);
    wrote("src/more.rs", b"the second turn\n");
    let work_two = commit("W2");
    wrote("src/earlier.rs", b"the worker wrote over the tip's own\n");
    wrote("src/main_moved.rs", b"and over main's\n");
    let wrote_over = commit("W3");
    let bare = scratch.0.join("mirror.git");
    let bare_text = bare.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_text, &bare_text]).expect("a bare clone");
    Branched {
        bare,
        main_0,
        tip,
        work_one,
        main_later,
        merged,
        work_two,
        wrote_over,
    }
}

/// What a return changed, measured against the contract's base `base`.
fn changed_from(mirror: &Path, base: &str, head: &str) -> Changes {
    changes(
        mirror,
        base,
        &tree_of(mirror, head),
        ContextAccess::Absent,
        soon(),
    )
    .expect("read")
    .expect("measured")
}

/// The paths of a changed set, as text, in order.
fn names(paths: &BTreeSet<RepoPath>) -> Vec<&str> {
    paths.iter().map(RepoPath::as_str).collect()
}

/// A task whose contract was written against its resident's branch tip,
/// ahead of main, keeps that tip's own changes out of its turn: what it
/// touched is measured from the base its contract names, not from where
/// its head meets main.
#[test]
fn a_contract_base_ahead_of_main_measures_the_turn_from_that_base() {
    let scratch = Scratch::new("seal-git-base-ahead");
    let repo = branched(&scratch);
    let changed = changed_from(&repo.bare, &repo.tip, &repo.work_one);
    assert_eq!(
        names(&changed.touched),
        ["src/work.rs"],
        "the branch tip's own `earlier.rs` is no change of this turn"
    );
    assert_eq!(names(&changed.added), ["src/work.rs"]);
    // Measured from where the head meets main instead, the tip's own file
    // would be the task's: that is the reading this fixes.
    let from_main = changed_from(&repo.bare, &repo.main_0, &repo.work_one);
    assert_eq!(
        names(&from_main.touched),
        ["src/earlier.rs", "src/work.rs"],
        "a contract based on main does measure both"
    );
}

/// A revision of such a task, after the controller merged a main that had
/// moved, keeps both sides' own changes out: only the worker's own turns
/// are its touched paths, across every revision of it.
#[test]
fn a_revision_after_a_main_merge_keeps_only_the_workers_own_turns() {
    let scratch = Scratch::new("seal-git-across");
    let repo = branched(&scratch);
    let changed = changed_from(&repo.bare, &repo.tip, &repo.work_two);
    assert_eq!(
        names(&changed.touched),
        ["src/more.rs", "src/work.rs"],
        "neither the tip's `earlier.rs` nor main's `main_moved.rs`"
    );
    assert_eq!(names(&changed.added), ["src/more.rs", "src/work.rs"]);
    // The merge itself holds the task's earlier work, so it is never the
    // base a turn is measured from: measured from the merge, W1 would be
    // lost.
    let from_merge = changed_from(&repo.bare, &repo.merged, &repo.work_two);
    assert_eq!(names(&from_merge.touched), ["src/more.rs"]);
}

/// A worker that writes over a file of its branch tip, or of the main the
/// controller merged in, is caught: such a path is its own change, counted
/// among its touched paths and refused outside its leases.
#[test]
fn a_worker_writing_over_either_sides_own_file_is_caught() {
    let scratch = Scratch::new("seal-git-wrote-over");
    let repo = branched(&scratch);
    let changed = changed_from(&repo.bare, &repo.tip, &repo.wrote_over);
    assert_eq!(
        names(&changed.touched),
        [
            "src/earlier.rs",
            "src/main_moved.rs",
            "src/more.rs",
            "src/work.rs"
        ],
        "both sides' files are the worker's own once it writes them"
    );
    assert_eq!(
        names(&changed.added),
        ["src/more.rs", "src/work.rs"],
        "the files it added are still only its own"
    );
    let mut held = super::stub::held(612, None);
    held.contract.leases = [FileLockLease {
        path: LeasePath::Dir(path("src/mine")),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    held.contract.invariants = [Invariant::LeasesRespected {}].into();
    let turn = tree_of(&repo.bare, &repo.wrote_over);
    let violations = check(&held.contract, &changed.touched, &changed.added, &turn)
        .expect("checked")
        .iter()
        .map(Violation::describe)
        .collect::<Vec<_>>()
        .join("; ");
    for name in names(&changed.touched) {
        assert!(violations.contains(name), "{name}: {violations}");
    }
}

/// A return that does not descend from the base it was delivered on is no
/// work of this delivery: the controller's guard hands back a conflicted
/// merge's first parent as the head, and that parent is strictly behind
/// the base.
#[test]
fn a_head_behind_its_base_is_no_descendant_of_it() {
    let scratch = Scratch::new("seal-git-behind");
    let repo = branched(&scratch);
    let within = soon();
    assert!(
        is_ancestor(&repo.bare, &repo.merged, &repo.work_two, within).expect("read"),
        "a later commit descends from the merge"
    );
    assert!(
        !is_ancestor(&repo.bare, &repo.work_two, &repo.merged, within).expect("read"),
        "and the merge's first parent is behind it"
    );
    assert!(
        is_ancestor(&repo.bare, &repo.work_one, &repo.merged, within).expect("read"),
        "the first parent is an ancestor of the merge, never its descendant"
    );
    assert!(
        !is_ancestor(&repo.bare, &repo.merged, &repo.work_one, within).expect("read"),
        "which is the reading a return of the merge unchanged would get"
    );
    // A commit the mirror does not hold is the host's error, never an
    // answer git never gave.
    let absent = is_ancestor(&repo.bare, &"0".repeat(40), &repo.work_two, within);
    assert!(absent.is_err(), "{absent:?}");
    assert!(
        !holds_commit(&repo.bare, &"0".repeat(40), within).expect("read"),
        "and the mirror says it holds none"
    );
    assert!(holds_commit(&repo.bare, &repo.main_later, within).expect("read"));
}

/// A contract base the mirror cannot be asked about at all is the host's
/// own error, and one it answers for with no such commit is an error too:
/// never a measurement from main instead. Measured from main, the branch
/// tip's own work would be read as this task's and refused outside its
/// leases, and a fetch the pass still owes would be taken for a base the
/// task never had. An object that is not a commit is told apart from
/// both, without an error.
#[test]
fn a_contract_base_git_cannot_look_up_is_an_error_never_measured_from_main() {
    let scratch = Scratch::new("seal-git-base-absent");
    let repo = branched(&scratch);
    let within = soon();
    // A directory that is no repository: git fails every lookup in it,
    // and that is not an answer about the commit.
    let nowhere = scratch.0.join("not-a-repository");
    std::fs::create_dir_all(&nowhere).expect("a directory");
    let broken = holds_commit(&nowhere, &repo.main_later, within);
    assert!(broken.is_err(), "{broken:?}");
    // A tree is an object the mirror holds and no commit, said without
    // an error.
    let bare = repo.bare.to_string_lossy().to_string();
    let tree = git(&[
        "--git-dir",
        &bare,
        "rev-parse",
        &format!("{}^{{tree}}", repo.main_later),
    ])
    .expect("the tree of main");
    assert!(
        !holds_commit(&repo.bare, tree.trim(), within).expect("read"),
        "a tree is no commit"
    );
    // And a base the mirror holds no object for leaves the seal for a
    // later pass, with nothing measured.
    let absent = changes(
        &repo.bare,
        &"0".repeat(40),
        &tree_of(&repo.bare, &repo.work_one),
        ContextAccess::Absent,
        within,
    );
    assert!(
        matches!(&absent, Err(why) if why.contains("does not hold contract base")),
        "{absent:?}"
    );
    // Not vacuous: the same return, from a base the mirror does hold, is
    // measured as before.
    assert_eq!(
        names(&changed_from(&repo.bare, &repo.tip, &repo.work_one).touched),
        ["src/work.rs"]
    );
}

/// Every bounded run is stopped at its deadline, whatever the child does:
/// one that stalls before writing, one that closes its output and then
/// stalls, and one that exits leaving a descendant holding its output
/// open. Each answers well within a second, so nothing here waits on a
/// pipe or a process without a bound.
#[test]
fn a_run_is_stopped_at_its_deadline_whatever_holds_its_pipes() {
    let stalls = [
        // Nothing written, and no exit until long past the deadline.
        ("stalls", "sleep 5"),
        // Its output closed at once, and still no exit.
        ("closes its output", "exec >/dev/null 2>/dev/null; sleep 5"),
        // Gone at once, its output left open by a descendant of its own.
        ("leaves its output held", "sleep 5 & exit 0"),
    ];
    for (what, script) in stalls {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("a child");
        let began = Instant::now();
        let deadline = began
            .checked_add(Duration::from_millis(80))
            .expect("a deadline");
        let run = piped(child, what, 64, deadline);
        assert!(
            matches!(&run, Err(why) if why.contains("deadline")),
            "{what}: {run:?}"
        );
        assert!(
            began.elapsed() < Duration::from_secs(2),
            "{what}: answered in {:?}",
            began.elapsed()
        );
    }
    // Not vacuous: a child that writes and ends within its deadline is
    // read whole.
    let child = Command::new("/bin/sh")
        .args(["-c", "printf done"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("a child");
    let run = piped(child, "writes", 64, soon()).expect("read");
    assert_eq!(run.read(), (true, b"done".as_slice()));
}

/// A run whose standard error a descendant still holds open is the
/// host's own error, though the child itself ended well: a caller that
/// accepts the status a run ended with (a `merge-tree` conflict ends 1)
/// is never handed a run whose message could not be read.
#[test]
fn a_run_holding_its_stderr_open_is_an_error_though_it_ended_well() {
    // Its output written and closed, its standard error left open by a
    // descendant of its own, and gone at once, well.
    let child = Command::new("/bin/sh")
        .args(["-c", "printf done; (exec 1>&-; sleep 5) & exit 0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("a child");
    let began = Instant::now();
    let deadline = began
        .checked_add(Duration::from_secs(1))
        .expect("a deadline");
    let run = piped(child, "holds its stderr", 64, deadline);
    assert!(
        matches!(&run, Err(why) if why.contains("stderr held open")),
        "{run:?}"
    );
    // Within the quarter second a pipe of a run that is over is drained
    // for, never the whole deadline.
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "answered in {:?}",
        began.elapsed()
    );
}

/// A run that wrote more to its standard error than may be read is the
/// host's own error, however well it ended and however little it wrote
/// to its output: a message read in part says nothing dependable about
/// what git did, so no answer is taken from such a run. Told from the
/// drain's own answer, so a child that wrote it all in one go and was
/// gone before the run was looked in on again is that error too — read
/// from the flag alone, a run that outran it would have ended well.
#[test]
fn a_run_past_its_stderr_cap_is_an_error_though_it_ended_well() {
    // One byte on its output and a clean exit either way; far more than
    // the cap on its standard error, written slowly enough to be seen
    // while it runs, and written at once and gone.
    for (what, script) in [
        (
            "slowly",
            "printf x; i=0; while [ $i -lt 64 ]; do printf '%01024d' $i >&2; \
             i=$((i + 1)); done; exit 0",
        ),
        ("at once", "printf x; printf '%020480d' 0 >&2; exit 0"),
    ] {
        let child = Command::new("/bin/sh")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("a child");
        let run = piped(child, "says too much", 64, soon());
        assert!(
            matches!(&run, Err(why) if why.contains("standard error")),
            "{what}: {run:?}"
        );
    }
}

/// A child that writes past its cap and is gone before the run is looked
/// in on again is over its cap, never a run that ended well with nothing
/// to show: its own drain sets that flag before it hands its output over,
/// and the flag is read after. Read the other way round, a `diff-tree` of
/// a huge return would report no changed path at all.
#[test]
fn a_fast_child_past_its_cap_is_over_it_and_no_empty_success() {
    let child = Command::new("/bin/sh")
        .args(["-c", "printf 12345"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("a child");
    let run = piped(child, "writes past its cap", 1, soon()).expect("the run answers");
    let (ended_well, out) = run.read();
    assert!(!ended_well, "over its cap, never a success");
    assert!(out.is_empty(), "and what it wrote is not kept: {out:?}");
}

/// A registry the host could not read at all is no violation of the
/// worker's: the check hands back an error and the seal waits for a later
/// pass, where a registry read but not understood refuses the draft.
#[test]
fn a_registry_the_host_cannot_read_leaves_the_seal_for_a_later_pass() {
    let scratch = Scratch::new("seal-git-registry-host");
    let (bare, head) = mirror(
        &scratch,
        &[("src/fix.rs", b"one\n"), (REGISTRY, b"{\"v\":1}\n")],
    );
    let mut contracted = super::stub::held(612, None);
    contracted.contract.invariants = [Invariant::RegistryCoversFiles {}].into();
    let touched: BTreeSet<RepoPath> = [path("src/fix.rs")].into();
    let gone = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("one second ago");
    let past = GitTree::new(&bare, &head, ContextAccess::Absent, gone);
    let unread = check(&contracted.contract, &touched, &touched, &past);
    assert!(
        matches!(&unread, Err(why) if why.contains("deadline")),
        "{unread:?}"
    );
    let read = check(
        &contracted.contract,
        &touched,
        &touched,
        &tree_of(&bare, &head),
    )
    .expect("checked");
    assert!(
        matches!(read.as_slice(), [Violation::RegistryUnreadable { .. }]),
        "{read:?}"
    );
}

/// A branched history where both sides changed one file, each on lines of
/// its own: `main` holds `src/shared.rs` (twenty lines) and
/// `src/base.rs`, the task's branch tip (the base its contract names)
/// rewrites that file's first line, the main that moved since rewrites
/// its last, and the controller's merge `M` carries both. On `M` the
/// worker's `W` touches only `src/work.rs`; the `W2` after it also
/// rewrites the file's tenth line.
struct SharedLines {
    bare: PathBuf,
    tip: String,
    work: String,
    wrote_shared: String,
}

/// [`SharedLines`] built with real git in `scratch`.
fn shared_lines(scratch: &Scratch) -> SharedLines {
    let seed = scratch.0.join("seed");
    let seed_text = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_text]).expect("init");
    let wrote = |name: &str, bytes: &[u8]| {
        let file = seed.join(name);
        std::fs::create_dir_all(file.parent().expect("a parent")).expect("dirs");
        std::fs::write(&file, bytes).expect("write");
    };
    // One line of a file rewritten, the rest of it kept: what each side
    // of the merge does, and what the worker does after it.
    let edit = |name: &str, which: usize, text: &str| {
        let file = seed.join(name);
        let held = std::fs::read_to_string(&file).expect("read");
        let mut lines: Vec<String> = held.lines().map(ToString::to_string).collect();
        lines[which - 1] = text.to_string();
        std::fs::write(&file, lines.join("\n") + "\n").expect("write");
    };
    let run = |arguments: &[&str]| {
        let mut all = vec!["-C", seed_text.as_str()];
        all.extend_from_slice(arguments);
        git(&all).expect("git")
    };
    let commit = |message: &str| {
        run(&["add", "-A"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            message,
        ]);
        run(&["rev-parse", "HEAD"])
    };
    let twenty = (1..=20).fold(String::new(), |mut text, line| {
        let _ = writeln!(text, "line {line}");
        text
    });
    wrote("src/shared.rs", twenty.as_bytes());
    wrote("src/base.rs", b"the base\n");
    commit("main 0");
    run(&["checkout", "-q", "-b", "task"]);
    edit("src/shared.rs", 1, "line 1, as the branch tip wrote it");
    let tip = commit("the resident's branch tip");
    run(&["checkout", "-q", "main"]);
    edit("src/shared.rs", 20, "line 20, as main wrote it");
    commit("main 1");
    run(&["checkout", "-q", "task"]);
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "merge",
        "--no-ff",
        "--no-edit",
        "--no-gpg-sign",
        "-q",
        "main",
    ]);
    wrote("src/work.rs", b"the turn's own\n");
    let work = commit("W");
    edit("src/shared.rs", 10, "line 10, as the worker wrote it");
    let wrote_shared = commit("W2");
    let bare = scratch.0.join("mirror.git");
    let bare_text = bare.to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_text, &bare_text]).expect("a bare clone");
    SharedLines {
        bare,
        tip,
        work,
        wrote_shared,
    }
}

/// A file both sides of the controller's merge changed, each on lines of
/// its own, is no change of the worker's turn: what the task touched is
/// what its return holds over the very merge the controller made, so the
/// merge of two disjoint edits is neither side's doing and the turn keeps
/// its one leased file. The worker's own edit of that file is its own
/// change, and outside its lease it is refused.
#[test]
fn a_clean_merge_of_disjoint_lines_is_no_change_of_the_turn() {
    let scratch = Scratch::new("seal-git-merged-lines");
    let repo = shared_lines(&scratch);
    let changed = changed_from(&repo.bare, &repo.tip, &repo.work);
    assert_eq!(
        names(&changed.touched),
        ["src/work.rs"],
        "`src/shared.rs` merged clean: neither side's lines are the turn's"
    );
    assert_eq!(names(&changed.added), ["src/work.rs"]);
    let mut held = super::stub::held(612, None);
    held.contract.leases = [FileLockLease {
        path: LeasePath::File(path("src/work.rs")),
        mode: LeaseMode::Exclusive,
    }]
    .into();
    held.contract.invariants = [Invariant::LeasesRespected {}].into();
    let turn = tree_of(&repo.bare, &repo.work);
    assert!(
        check(&held.contract, &changed.touched, &changed.added, &turn)
            .expect("checked")
            .is_empty(),
        "the turn keeps its lease"
    );
    // The worker's own edit of that file, after the same merge, is its
    // own change and nobody else's.
    let own = changed_from(&repo.bare, &repo.tip, &repo.wrote_shared);
    assert_eq!(names(&own.touched), ["src/shared.rs", "src/work.rs"]);
    assert_eq!(names(&own.added), ["src/work.rs"]);
    let after = tree_of(&repo.bare, &repo.wrote_shared);
    let violations = check(&held.contract, &own.touched, &own.added, &after).expect("checked");
    let [Violation::OutsideLeases { paths }] = violations.as_slice() else {
        panic!("outside its leases: {violations:?}");
    };
    assert_eq!(
        paths.iter().map(RepoPath::as_str).collect::<Vec<_>>(),
        ["src/shared.rs"]
    );
}
