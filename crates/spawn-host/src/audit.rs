//! The audit findings of PR #2 that apply to the pure D6 store:
//! files an agent can swap with FIFOs or sockets are opened safely
//! without blocking, and special filesystem objects never wedge a
//! checkpoint or merge.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use spawn_cas::{Digest, Snapshot, Tree, TreeEntry};
use spawn_core::id::BranchName;
use spawn_core::port::{BaseMerge, Commit, WorkspaceStore};

use crate::cas_merkle::{CasMerkleStore, InMemoryRefLedger, format_commit_body};
use crate::d6_workspace::D6Workspace;

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir();
    let parent = if root.as_os_str().len() > 40 && Path::new("/tmp").is_dir() {
        std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
    } else {
        root
    };
    let directory = parent.join(format!("sa-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("scratch");
    directory
}

fn seed_readme_on_main(
    cas: &CasMerkleStore,
    store: &D6Workspace<InMemoryRefLedger>,
    expected_base: Option<&Digest>,
    content: &[u8],
    message: &str,
) -> Digest {
    let (blob, len) = cas.put_bytes_blob(content).expect("put blob");
    let tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(b"README.md".to_vec(), &blob, len)])
                .expect("tree"),
        )
        .expect("put tree");
    let snap = cas
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree,
            parents: expected_base.into_iter().cloned().collect(),
            commit_body: format_commit_body(
                "spawn <s@l> 1700000010 +0000",
                "spawn <s@l> 1700000010 +0000",
                message,
            ),
        })
        .expect("put snap");
    store
        .land_main_snapshot(expected_base, &snap, expected_base.map(|_| 1), "audit seed")
        .expect("land main");
    snap
}

/// A D6 store with `README.md` on `main`, and `agent_a` mounted under `<base>/work`.
fn mounted(
    base: &Path,
) -> (
    Arc<CasMerkleStore>,
    Arc<D6Workspace<InMemoryRefLedger>>,
    Digest,
    spawn_core::id::WorkspaceId,
) {
    let cas = Arc::new(CasMerkleStore::open(base.join("cas")).expect("open cas"));
    let ledger = Arc::new(InMemoryRefLedger::new());
    let store = Arc::new(D6Workspace::new(
        "audit",
        base.join("work"),
        cas.clone(),
        ledger,
        crate::workspace_rules::DEFAULT_MAX_FILE_BYTES,
    ));
    let main_snap = seed_readme_on_main(&cas, &store, None, b"base\n", "base\n");
    let branch = BranchName::new("agent_a").expect("branch");
    store.ensure_branch(&branch, None).expect("ensure");
    let workspace = store.mount(&branch).expect("mount");
    (cas, store, main_snap, workspace)
}

fn mkfifo(path: &Path) {
    assert!(
        Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("mkfifo")
            .success()
    );
}

/// Run `work` on a thread; whether it returned within `limit`. A thread
/// still blocked is released by `unblock` before this returns.
fn finishes_within(
    limit: Duration,
    work: impl FnOnce() + Send + 'static,
    unblock: impl FnOnce(),
) -> bool {
    let (done, finished) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        work();
        let _ = done.send(());
    });
    let returned = finished.recv_timeout(limit).is_ok();
    if !returned {
        unblock();
    }
    let _ = worker.join();
    returned
}

/// Open the FIFO for writing and close it: a reader blocked in its open
/// gets end of file.
fn release_fifo(path: &Path) {
    let _ = std::fs::OpenOptions::new().write(true).open(path);
}

/// M14: with a merge of main pending (conflict markers in README.md), the
/// agent puts a FIFO at README.md; the next merge of main opens it with
/// non-regular checks (`open_regular`) without blocking on the FIFO.
#[test]
fn audit_m14_a_fifo_at_a_conflicted_path_does_not_block_the_merge() {
    let base = scratch("m14");
    let (cas, store, main0, workspace) = mounted(&base);
    let directory = PathBuf::from(workspace.path());
    std::fs::write(directory.join("README.md"), "mine\n").expect("write");
    assert!(matches!(
        store.commit(&workspace, "mine").expect("commit"),
        Commit::Created(_)
    ));
    seed_readme_on_main(&cas, &store, Some(&main0), b"theirs\n", "theirs\n");
    assert!(matches!(
        store.merge_base(&workspace).expect("merge"),
        BaseMerge::Conflicted { marked: true, .. }
    ));
    let readme = directory.join("README.md");
    std::fs::remove_file(&readme).expect("remove");
    mkfifo(&readme);
    let returned = {
        let (store, workspace) = (Arc::clone(&store), workspace.clone());
        finishes_within(
            Duration::from_secs(3),
            move || {
                let _ = store.merge_base(&workspace);
            },
            || release_fifo(&readme),
        )
    };
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        returned,
        "merge_base blocked on a FIFO at a conflicted path"
    );
}

/// D: a FIFO or socket inside the workspace is never opened for hashing and
/// finishes promptly without blocking (failing closed cleanly on scan).
#[test]
fn a_special_file_in_the_workspace_does_not_block_commit() {
    let base = scratch("special");
    let (_cas, store, _main0, workspace) = mounted(&base);
    let directory = PathBuf::from(workspace.path());
    let readme = directory.join("README.md");
    std::fs::remove_file(&readme).expect("remove");
    mkfifo(&readme);
    mkfifo(&directory.join("new.fifo"));
    let socket = std::os::unix::net::UnixListener::bind(directory.join("agent.sock"))
        .expect("a socket in the workspace");
    std::fs::write(directory.join("work.txt"), "mine\n").expect("write");
    let committed = {
        let (store, workspace) = (Arc::clone(&store), workspace.clone());
        let fifo = readme.clone();
        let (done, finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = done.send(store.commit(&workspace, "with special files"));
        });
        let committed = finished.recv_timeout(Duration::from_secs(5));
        if committed.is_err() {
            release_fifo(&fifo);
        }
        let _ = worker.join();
        committed
    };
    drop(socket);
    let _ = std::fs::remove_dir_all(&base);
    assert!(
        matches!(committed, Ok(Err(_))),
        "special objects fail closed immediately without blocking: {committed:?}"
    );
}
