//! The engine's runtime files and checkpoints (docs/storage.md, "The
//! engine's runtime files"): what Claude Code writes for itself under
//! `.claude/` never enters a checkpoint, whatever the project's
//! `.gitignore` says, while the `.claude/` files a project commits do, and
//! a runtime file the project already tracks is never dropped by Spawn.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spawn_core::id::{BranchName, WorkspaceId};
use spawn_core::port::{BaseMerge, Commit, SetAside, WorkspaceStore};
use spawn_host::{
    CasMerkleStore, D6RefKind, D6Workspace, InMemoryRefLedger, PublishRequest, Scratch,
    merge_snapshots,
};

fn build_tree_from_map(cas: &CasMerkleStore, files: BTreeMap<&str, &[u8]>) -> spawn_cas::Digest {
    #[derive(Default)]
    struct Node<'a> {
        files: BTreeMap<Vec<u8>, &'a [u8]>,
        dirs: BTreeMap<Vec<u8>, Node<'a>>,
    }
    fn insert<'a>(node: &mut Node<'a>, parts: &[&str], bytes: &'a [u8]) {
        if parts.len() == 1 {
            node.files.insert(parts[0].as_bytes().to_vec(), bytes);
        } else {
            insert(
                node.dirs.entry(parts[0].as_bytes().to_vec()).or_default(),
                &parts[1..],
                bytes,
            );
        }
    }
    fn build(cas: &CasMerkleStore, node: &Node<'_>) -> spawn_cas::Digest {
        let mut entries = Vec::new();
        for (name, bytes) in &node.files {
            let (digest, size) = cas.put_bytes_blob(bytes).expect("blob");
            entries.push(spawn_cas::TreeEntry::file(name.clone(), &digest, size));
        }
        for (name, sub) in &node.dirs {
            let sub_digest = build(cas, sub);
            entries.push(spawn_cas::TreeEntry::dir(name.clone(), &sub_digest));
        }
        let tree = spawn_cas::Tree::from_entries(entries).expect("tree");
        cas.put_tree_cached(&tree).expect("put tree")
    }

    let mut root = Node::default();
    for (path, bytes) in files {
        let parts: Vec<&str> = path.split('/').collect();
        insert(&mut root, &parts, bytes);
    }
    build(cas, &root)
}

struct Project {
    _base: Scratch,
    cas: Arc<CasMerkleStore>,
    ledger: Arc<InMemoryRefLedger>,
    store: D6Workspace<InMemoryRefLedger>,
}

impl Project {
    fn new(tag: &str, files: &[(&str, &str)]) -> Self {
        let base = Scratch::new(&format!("spawn-runtime-{tag}"));
        let root = base.join("work");
        fs::create_dir_all(&root).expect("create the workspace root");
        let cas = Arc::new(CasMerkleStore::open(root.join(".d6/cas")).expect("cas"));
        let ledger = Arc::new(InMemoryRefLedger::new());
        let map: BTreeMap<&str, &[u8]> = files.iter().map(|(k, v)| (*k, v.as_bytes())).collect();
        let tree = build_tree_from_map(&cas, map);
        let body = spawn_host::format_commit_body(
            "spawn-test <spawn@localhost> 1000 +0000",
            "spawn-test <spawn@localhost> 1000 +0000",
            "base\n",
        );
        cas.publish_snapshot(
            ledger.as_ref(),
            &PublishRequest {
                project: "proj-runtime",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: None,
                tree: &tree,
                parents: &[],
                commit_body: &body,
                created_at_ms: 1_000_000,
                reason: "seed main",
                landing_task_id: None,
            },
        )
        .expect("publish main");
        let store = D6Workspace::new(
            "proj-runtime",
            &root,
            Arc::clone(&cas),
            Arc::clone(&ledger),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        );
        Self {
            _base: base,
            cas,
            ledger,
            store,
        }
    }

    fn mount(&self) -> (WorkspaceId, PathBuf) {
        self.store
            .ensure_branch(&agent(), None)
            .expect("create the branch");
        let workspace = self.store.mount(&agent()).expect("mount");
        let directory = PathBuf::from(workspace.path());
        (workspace, directory)
    }

    fn files_of(&self, reference: &str) -> Vec<String> {
        let snap = self.store.resolve_snapshot(reference).expect("resolve ref");
        let flat = self.cas.flatten_tree(&snap.tree).expect("flatten");
        flat.keys()
            .map(|bytes| String::from_utf8(bytes.clone()).expect("utf8"))
            .collect()
    }

    fn file_text(&self, reference: &str, file: &str) -> String {
        let snap = self.store.resolve_snapshot(reference).expect("resolve ref");
        let flat = self.cas.flatten_tree(&snap.tree).expect("flatten");
        let digest = flat
            .get(file.as_bytes())
            .expect("file present")
            .digest()
            .expect("blob");
        String::from_utf8(self.cas.cas().read_blob(&digest).expect("read")).expect("utf8")
    }

    fn advance_main(&self, files: &[(&str, &str)], message: &str) -> spawn_host::LedgerSnapshot {
        static NEXT_AT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(2_000);
        let at_ms = NEXT_AT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let prev = self
            .store
            .main_snapshot()
            .expect("main")
            .expect("main exists");
        let map: BTreeMap<&str, &[u8]> = files.iter().map(|(k, v)| (*k, v.as_bytes())).collect();
        let tree = build_tree_from_map(&self.cas, map);
        let author = format!("spawn-test <spawn@localhost> {} +0000", at_ms / 1000);
        let body = spawn_host::format_commit_body(&author, &author, &format!("{message}\n"));
        let parents = [prev.id.clone()];
        self.cas
            .publish_snapshot(
                self.ledger.as_ref(),
                &PublishRequest {
                    project: "proj-runtime",
                    ref_name: "main",
                    kind: D6RefKind::Main,
                    expected_ref: Some(&prev.id),
                    tree: &tree,
                    parents: &parents,
                    commit_body: &body,
                    created_at_ms: at_ms,
                    reason: message,
                    landing_task_id: Some(1),
                },
            )
            .expect("land main");
        self.store.main_snapshot().expect("main").expect("updated")
    }
}

fn write(directory: &Path, path: &str, text: &str) {
    let path = directory.join(path);
    fs::create_dir_all(path.parent().expect("a parent")).expect("create the parent");
    fs::write(path, text).expect("write a file");
}

fn agent() -> BranchName {
    BranchName::new("agent_engine").expect("valid branch")
}

/// The files the engine writes for itself, the ones the task names first:
/// its scheduler lock and a file in one of its worktrees.
const LOCK: &str = ".claude/scheduled_tasks.lock";
const WORKTREE_FILE: &str = ".claude/worktrees/fix-login/src/main.rs";
const LOCK_TEXT: &str = r#"{"sessionId":"55eb6112","pid":4008474,"acquiredAt":1793939007182}"#;

#[test]
fn a_checkpoint_commits_none_of_the_engines_runtime_files_and_the_projects_claude_files() {
    // The project ignores its build output only, and its negations would
    // re-include the engine's files over any lower rule: no rule of the
    // project decides what a checkpoint takes.
    let project = Project::new(
        "untracked",
        &[
            ("README.md", "base\n"),
            (
                ".gitignore",
                "/build\n!.claude/scheduled_tasks.lock\n!.claude/worktrees/\n",
            ),
        ],
    );
    let (workspace, directory) = project.mount();
    write(&directory, LOCK, LOCK_TEXT);
    write(&directory, WORKTREE_FILE, "fn main() {}\n");
    // The rest of the engine's own list, and its lock at any depth.
    write(
        &directory,
        ".claude/scheduled_tasks.json",
        "{\"tasks\":[]}\n",
    );
    write(&directory, ".claude/checkpoints/one/state", "x\n");
    write(&directory, ".claude/agent-memory-local/notes.md", "x\n");
    write(&directory, "tools/.claude/scheduled_tasks.lock", LOCK_TEXT);
    // What a project commits under `.claude/` on purpose.
    write(
        &directory,
        ".claude/settings.json",
        "{\"model\":\"opus\"}\n",
    );
    write(&directory, ".claude/agents/reviewer.md", "Review.\n");
    write(&directory, ".claude/worktrees.md", "Not a worktree.\n");
    write(&directory, "src/lib.rs", "pub fn f() {}\n");

    assert!(matches!(
        project.store.commit(&workspace, "work").expect("commit"),
        Commit::Created(_)
    ));
    let files = project.files_of(&agent().to_string());
    for committed in [
        ".claude/settings.json",
        ".claude/agents/reviewer.md",
        ".claude/worktrees.md",
        "src/lib.rs",
    ] {
        assert!(
            files.iter().any(|file| file == committed),
            "{committed}: {files:?}"
        );
    }
    for runtime in [
        LOCK,
        WORKTREE_FILE,
        ".claude/scheduled_tasks.json",
        ".claude/checkpoints/one/state",
        ".claude/agent-memory-local/notes.md",
        "tools/.claude/scheduled_tasks.lock",
    ] {
        assert!(
            !files.iter().any(|file| file == runtime),
            "{runtime}: {files:?}"
        );
    }
    // The engine rewrites its lock and works in its worktree: no change.
    write(&directory, LOCK, "{\"sessionId\":\"another\"}");
    write(&directory, WORKTREE_FILE, "fn main() { todo!() }\n");
    assert_eq!(
        project.store.commit(&workspace, "again").expect("commit"),
        Commit::Unchanged
    );
    // The files stay in the workspace: the engine still holds them.
    assert!(directory.join(LOCK).is_file());
    assert!(directory.join(WORKTREE_FILE).is_file());
    project.store.unmount(&workspace).expect("unmount");
}

/// A runtime file the project already tracks (Supply PA's `main` held
/// `.claude/scheduled_tasks.lock`) is the owner's to remove: a checkpoint
/// treats it as any tracked file, and a remount after an interruption never
/// drops it. An untracked runtime file beside it still stays out.
#[test]
fn a_runtime_file_the_project_tracks_is_committed_like_any_tracked_file() {
    let project = Project::new(
        "tracked",
        &[
            ("README.md", "base\n"),
            (LOCK, "{\"sessionId\":\"committed\"}"),
        ],
    );
    let (workspace, directory) = project.mount();
    assert!(directory.join(LOCK).is_file(), "the mount exports it");
    write(&directory, LOCK, LOCK_TEXT);
    write(&directory, WORKTREE_FILE, "fn main() {}\n");
    assert!(matches!(
        project.store.commit(&workspace, "work").expect("commit"),
        Commit::Created(_)
    ));
    let reference = agent().to_string();
    assert_eq!(project.file_text(&reference, LOCK), LOCK_TEXT);
    assert!(
        !project
            .files_of(&reference)
            .contains(&WORKTREE_FILE.to_string())
    );

    // A fresh mount knows nothing beyond branch state: the tracked file stays all the same.
    project.store.unmount(&workspace).expect("unmount");
    let workspace = project.store.mount(&agent()).expect("remount");
    let directory = PathBuf::from(workspace.path());
    assert_eq!(
        project
            .store
            .commit(&workspace, "fresh remount")
            .expect("commit"),
        Commit::Unchanged
    );

    // The engine releases its lock: the deletion is the workspace's, and a
    // later lock of a new session is untracked, so it stays out.
    fs::remove_file(directory.join(LOCK)).expect("release the lock");
    assert!(matches!(
        project
            .store
            .commit(&workspace, "released")
            .expect("commit"),
        Commit::Created(_)
    ));
    assert!(!project.files_of(&reference).contains(&LOCK.to_string()));
    write(&directory, LOCK, "{\"sessionId\":\"next\"}");
    assert_eq!(
        project
            .store
            .commit(&workspace, "relocked")
            .expect("commit"),
        Commit::Unchanged
    );
    project.store.unmount(&workspace).expect("unmount");
}

/// A set-aside commits the workspace as it was: the engine's runtime files
/// stay out of that commit too, and a tracked one stays in.
#[test]
fn a_set_aside_keeps_the_work_but_not_the_engines_runtime_files() {
    let project = Project::new(
        "set-aside",
        &[
            ("README.md", "base\n"),
            (LOCK, "{\"sessionId\":\"committed\"}"),
        ],
    );
    let (_workspace, directory) = project.mount();
    write(&directory, "work.txt", "uncommitted work\n");
    write(&directory, WORKTREE_FILE, "fn main() {}\n");
    let SetAside::Created { kept, .. } = project
        .store
        .set_aside(&agent(), None, "set aside")
        .expect("set aside")
    else {
        panic!("the work is set aside");
    };
    let files = project.files_of(kept.as_str());
    assert!(files.contains(&"work.txt".to_string()), "{files:?}");
    assert!(files.contains(&LOCK.to_string()), "{files:?}");
    assert!(!files.contains(&WORKTREE_FILE.to_string()), "{files:?}");
}

/// The owner removes a tracked runtime file from `main` while the agent's
/// merge of `main` waits on its markers: the merge took the file out of the
/// workspace, the engine writes its lock again, and neither the checkpoint
/// with the markers in nor the one that resolves them puts it back (which
/// would undo the owner's removal when the branch lands).
#[test]
fn a_runtime_file_main_removes_during_a_pending_merge_stays_removed() {
    let project = Project::new(
        "pending",
        &[
            ("notes.txt", "base\n"),
            (LOCK, "{\"sessionId\":\"committed\"}"),
        ],
    );
    let (workspace, directory) = project.mount();
    write(&directory, "notes.txt", "agent\n");
    assert!(matches!(
        project
            .store
            .commit(&workspace, "agent's notes")
            .expect("commit"),
        Commit::Created(_)
    ));
    let main = project.advance_main(
        &[("notes.txt", "main\n")],
        "notes; the lock is not the project's",
    );
    assert!(matches!(
        project.store.merge_base(&workspace).expect("merge main"),
        BaseMerge::Conflicted { marked: true, .. }
    ));
    assert!(
        !directory.join(LOCK).exists(),
        "main's removal is in the workspace"
    );

    write(&directory, LOCK, LOCK_TEXT);
    let reference = agent().to_string();
    assert!(matches!(
        project
            .store
            .commit(&workspace, "markers still in")
            .expect("commit"),
        Commit::Created(_)
    ));
    assert!(!project.files_of(&reference).contains(&LOCK.to_string()));

    write(&directory, "notes.txt", "agent and main\n");
    assert!(matches!(
        project
            .store
            .commit(&workspace, "resolved")
            .expect("commit"),
        Commit::Created(_)
    ));
    let branch_snap = project
        .store
        .branch_snapshot(agent().as_str())
        .expect("snap")
        .expect("branch exists");
    assert!(
        branch_snap.parents.contains(&main.id),
        "the resolution is the merge: {:?}",
        branch_snap.parents
    );
    assert!(!project.files_of(&reference).contains(&LOCK.to_string()));
    project.store.unmount(&workspace).expect("unmount");
}

/// A workspace checkpointed before runtime exclusions (holding the engine's
/// lock and worktree while `main` never held them): the next checkpoint takes
/// them out of the branch while the engine keeps its files on disk.
#[test]
fn a_runtime_file_only_a_checkpoint_from_before_put_in_the_branch_leaves_it() {
    let project = Project::new("before", &[("README.md", "base\n")]);
    let reference = agent().to_string();
    let main_snap = project
        .store
        .main_snapshot()
        .expect("main")
        .expect("main exists");
    let dirty_tree = build_tree_from_map(
        &project.cas,
        BTreeMap::from([
            ("README.md", b"base\n".as_slice()),
            (LOCK, LOCK_TEXT.as_bytes()),
            (WORKTREE_FILE, b"fn main() {}\n".as_slice()),
            ("src/lib.rs", b"pub fn f() {}\n".as_slice()),
        ]),
    );
    let body = spawn_host::format_commit_body(
        "spawn-test <spawn@localhost> 1500 +0000",
        "spawn-test <spawn@localhost> 1500 +0000",
        "spawn checkpoint exec_212\n",
    );
    project
        .cas
        .publish_snapshot(
            project.ledger.as_ref(),
            &PublishRequest {
                project: "proj-runtime",
                ref_name: &reference,
                kind: D6RefKind::Branch,
                expected_ref: None,
                tree: &dirty_tree,
                parents: &[main_snap.id],
                commit_body: &body,
                created_at_ms: 1_500_000,
                reason: "pre-exclusion checkpoint",
                landing_task_id: None,
            },
        )
        .expect("publish dirty checkpoint");
    assert!(project.files_of(&reference).contains(&LOCK.to_string()));

    let workspace = project.store.mount(&agent()).expect("mount");
    let directory = PathBuf::from(workspace.path());
    write(&directory, "src/extra.rs", "pub fn g() {}\n");

    assert!(matches!(
        project
            .store
            .commit(&workspace, "after the deploy")
            .expect("commit"),
        Commit::Created(_)
    ));
    let files = project.files_of(&reference);
    assert!(files.contains(&"src/lib.rs".to_string()), "{files:?}");
    assert!(files.contains(&"src/extra.rs".to_string()), "{files:?}");
    assert!(!files.contains(&LOCK.to_string()), "{files:?}");
    assert!(!files.contains(&WORKTREE_FILE.to_string()), "{files:?}");
    assert!(directory.join(LOCK).is_file() && directory.join(WORKTREE_FILE).is_file());
    assert_eq!(
        project.store.commit(&workspace, "again").expect("commit"),
        Commit::Unchanged
    );
    project.store.unmount(&workspace).expect("unmount");
}

/// The owner removes a tracked runtime file from `main` while a branch holds
/// the engine's own version of it: the branch's next checkpoint lets it go as
/// well, so the landing is clean instead of a modify/delete conflict.
#[test]
fn a_runtime_file_the_owner_removes_from_main_leaves_the_branch_and_lands_clean() {
    let project = Project::new(
        "removed",
        &[
            ("README.md", "base\n"),
            (LOCK, "{\"sessionId\":\"committed\"}"),
        ],
    );
    let (workspace, directory) = project.mount();
    write(&directory, LOCK, LOCK_TEXT);
    write(&directory, "work.txt", "work\n");
    assert!(matches!(
        project.store.commit(&workspace, "work").expect("commit"),
        Commit::Created(_)
    ));
    let reference = agent().to_string();
    assert_eq!(project.file_text(&reference, LOCK), LOCK_TEXT);

    let main_snap =
        project.advance_main(&[("README.md", "base\n")], "the lock is not the project's");
    assert!(matches!(
        project
            .store
            .commit(&workspace, "after the owner's removal")
            .expect("commit"),
        Commit::Created(_)
    ));
    let files = project.files_of(&reference);
    assert!(!files.contains(&LOCK.to_string()), "{files:?}");
    assert!(files.contains(&"work.txt".to_string()), "{files:?}");
    assert!(directory.join(LOCK).is_file(), "the engine keeps its lock");

    let branch_snap = project
        .store
        .branch_snapshot(agent().as_str())
        .expect("snap")
        .expect("branch exists");
    let (_, report) = merge_snapshots(&project.cas, &main_snap.id, &branch_snap.id, None)
        .expect("merge snapshots");
    assert!(
        report.conflicts.is_empty(),
        "the landing is clean: {:?}",
        report.conflicts
    );
    project.store.unmount(&workspace).expect("unmount");
}

/// `main` adds a runtime file on purpose (a project that commits its
/// durable schedule) while the agent's merge of it waits on its markers:
/// the merge wrote it into the workspace, and it is the project's, so
/// neither checkpoint drops it (which would delete it from `main` when the
/// branch lands), while the engine's lock, written meanwhile, stays out.
#[test]
fn a_runtime_file_main_adds_during_a_pending_merge_stays() {
    const SCHEDULE: &str = ".claude/scheduled_tasks.json";
    let project = Project::new("added", &[("notes.txt", "base\n")]);
    let (workspace, directory) = project.mount();
    write(&directory, "notes.txt", "agent\n");
    assert!(matches!(
        project
            .store
            .commit(&workspace, "agent's notes")
            .expect("commit"),
        Commit::Created(_)
    ));
    project.advance_main(
        &[("notes.txt", "main\n"), (SCHEDULE, "{\"tasks\":[]}\n")],
        "notes, and the project's schedule",
    );
    assert!(matches!(
        project.store.merge_base(&workspace).expect("merge main"),
        BaseMerge::Conflicted { marked: true, .. }
    ));
    assert!(directory.join(SCHEDULE).is_file(), "the merge wrote it");
    write(&directory, LOCK, LOCK_TEXT);

    let reference = agent().to_string();
    assert!(matches!(
        project
            .store
            .commit(&workspace, "markers still in")
            .expect("commit"),
        Commit::Created(_)
    ));
    let files = project.files_of(&reference);
    assert!(files.contains(&SCHEDULE.to_string()), "{files:?}");
    assert!(!files.contains(&LOCK.to_string()), "{files:?}");
    write(&directory, "notes.txt", "agent and main\n");
    assert!(matches!(
        project
            .store
            .commit(&workspace, "resolved")
            .expect("commit"),
        Commit::Created(_)
    ));
    let files = project.files_of(&reference);
    assert!(files.contains(&SCHEDULE.to_string()), "{files:?}");
    assert!(!files.contains(&LOCK.to_string()), "{files:?}");
    project.store.unmount(&workspace).expect("unmount");
}
