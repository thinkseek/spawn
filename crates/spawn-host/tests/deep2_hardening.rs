//! Audit 35 regression matrix: UTF-8 trailer prefix safety, canonical Merkle
//! depth caps, iterative glob DP + bounded ignore/attribute reads, git object
//! size caps, ephemeral namespace protection, interactive observe_only gates,
//! malformed checkpoint digests, symlink-safe lock files, and runtime path
//! classification.

use std::fs;
use std::io::{BufRead as _, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use spawn_cas::{
    CommitActor, CommitOrigin, Digest, GitOid, Snapshot, Tree, TreeEntry, TreeEntryKind,
    TreeMutation, WorkBoundary, WorkChange, empty_tree_digest,
};
use spawn_core::port::KeySendError;
use spawn_core::tui::KeyChordSequence;
use spawn_host::herdr_global::HerdrGlobalClient;
use spawn_host::merkle_merge::{MergeCommitV2Spec, build_merge_commit_v2};
use spawn_host::{
    CaptureCheckpointRequest, CasMerkleStore, CheckpointCandidate, CheckpointExclusionReason,
    CheckpointIntegrity, CheckpointSelection, CheckpointTaskContext, D6Workspace, GitBorderAdapter,
    InMemoryRefLedger, MergeOptions, Scratch, TrackedSetPolicy, VerifiedCasObjects,
    capture_verifiable_checkpoint, merge_trees, select_valid_checkpoint,
};

fn run_git(dir: &Path, args: &[&str]) {
    let out = spawn_host::test_git_command()
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_fast_import(dir: &Path, script: &[u8]) {
    let mut child = spawn_host::test_git_command()
        .current_dir(dir)
        .arg("fast-import")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git fast-import: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fast_import_script(path: &str, content: &[u8], message: &[u8]) -> Vec<u8> {
    let mut script = Vec::new();
    script.extend_from_slice(b"commit refs/heads/main\n");
    script.extend_from_slice(b"committer Test <t@local> 1700000000 +0000\n");
    script.extend_from_slice(format!("data {}\n", message.len()).as_bytes());
    script.extend_from_slice(message);
    script.push(b'\n');
    script.extend_from_slice(format!("M 100644 inline {path}\n").as_bytes());
    script.extend_from_slice(format!("data {}\n", content.len()).as_bytes());
    script.extend_from_slice(content);
    script.push(b'\n');
    script
}

fn init_bare_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "--bare", "."]);
}

fn chain_tree(store: &CasMerkleStore, wraps: usize, content: &[u8]) -> Digest {
    let (blob, size) = store.put_bytes_blob(content).unwrap();
    let mut tree = store
        .put_tree_cached(&Tree::from_entries(vec![TreeEntry::file("f.txt", &blob, size)]).unwrap())
        .unwrap();
    for _ in 0..wraps {
        tree = store
            .put_tree_cached(&Tree::from_entries(vec![TreeEntry::dir("d", &tree)]).unwrap())
            .unwrap();
    }
    tree
}

#[test]
fn utf8_large_trailer_prefix_does_not_panic() {
    let scratch = Scratch::new("deep2-utf8");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let tree = store.cas().put_empty_tree().unwrap();
    let main_snap = Digest::from_raw_sha256([0x11; 32]);
    let branch_snap = Digest::from_raw_sha256([0x22; 32]);
    let commit = merge_commit(
        &store,
        &tree,
        &main_snap,
        &branch_snap,
        GitOid::from_bytes([1; 20]),
        GitOid::from_bytes([2; 20]),
        "éé€日日",
    )
    .unwrap();
    assert_eq!(commit.commit.intent.message, "éé€日日");

    let err = merge_commit(
        &store,
        &tree,
        &main_snap,
        &branch_snap,
        GitOid::from_bytes([1; 20]),
        GitOid::from_bytes([2; 20]),
        "subject\nSpawn-Large: abc",
    )
    .unwrap_err();
    assert!(err.to_string().contains("trailer"), "{err}");
}

fn merge_commit(
    store: &CasMerkleStore,
    tree: &Digest,
    main: &Digest,
    branch: &Digest,
    main_oid: GitOid,
    branch_oid: GitOid,
    message: &str,
) -> Result<spawn_host::merkle_merge::BuiltMergeCommitV2, spawn_host::D6StoreError> {
    let actor = CommitActor::System { id: "test".into() };
    build_merge_commit_v2(
        store,
        &MergeCommitV2Spec {
            main_snapshot: main,
            branch_snapshot: branch,
            merged_tree: tree,
            main_git_oid: Some(main_oid),
            branch_git_oid: Some(branch_oid),
            created_at_ms: 1_000,
            actor: &actor,
            origin: CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Checkpoint,
            },
            task_id: None,
            transcript_ref: None,
            message,
        },
    )
}

#[test]
fn merkle_walkers_reject_depth_over_128() {
    let scratch = Scratch::new("deep2-depth");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let empty = store.cas().put_empty_tree().unwrap();
    let ok_tree = chain_tree(&store, 128, b"ok");
    assert!(store.flatten_tree(&ok_tree).is_ok());

    let deep = chain_tree(&store, 129, b"leaf");
    assert!(
        store
            .flatten_tree(&deep)
            .unwrap_err()
            .to_string()
            .contains("depth")
    );
    assert!(
        store
            .project_tree_oid(&deep)
            .unwrap_err()
            .to_string()
            .contains("depth")
    );
    assert!(
        store
            .diff_tree_entries(&deep, &empty)
            .unwrap_err()
            .to_string()
            .contains("depth")
    );
    assert!(
        store
            .changed_paths(&deep, &empty)
            .unwrap_err()
            .to_string()
            .contains("depth")
    );
    assert!(
        store
            .materialize_tree(&deep, &scratch.path().join("mat"), None, None)
            .unwrap_err()
            .to_string()
            .contains("depth")
    );
    let snap = store
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree: empty.clone(),
            parents: Vec::new(),
            commit_body: Vec::new(),
        })
        .unwrap();
    let mut complete = VerifiedCasObjects::default();
    assert!(
        store
            .missing_object(&snap, &deep, &mut complete)
            .unwrap_err()
            .to_string()
            .contains("depth")
    );

    let base = chain_tree(&store, 129, b"base");
    let main = chain_tree(&store, 129, b"main");
    let branch = chain_tree(&store, 129, b"branch");
    let err = merge_trees(&store, &base, &main, &branch, &MergeOptions::default()).unwrap_err();
    assert!(err.to_string().contains("depth"), "{err}");
}

#[test]
fn git_import_rejects_depth_and_oversized_commit() {
    let scratch = Scratch::new("deep2-git");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let ledger = InMemoryRefLedger::new();
    let adapter = GitBorderAdapter::new();

    let deep_repo = scratch.path().join("deep.git");
    init_bare_repo(&deep_repo);
    let deep_path = format!("{}f", "d/".repeat(129));
    git_fast_import(
        &deep_repo,
        &fast_import_script(&deep_path, b"hi", b"deep tree\n"),
    );
    let err = adapter
        .import_bare_repo(&store, &ledger, "deep", &deep_repo, "test")
        .unwrap_err();
    assert!(err.to_string().contains("depth"), "{err}");

    let huge_repo = scratch.path().join("huge.git");
    init_bare_repo(&huge_repo);
    let huge_message = vec![b'x'; spawn_cas::CHUNK_MAX + 64];
    git_fast_import(
        &huge_repo,
        &fast_import_script("small.txt", b"ok", &huge_message),
    );
    let err = adapter
        .import_bare_repo(&store, &ledger, "huge", &huge_repo, "test")
        .unwrap_err();
    assert!(err.to_string().contains("too large"), "{err}");
}

#[test]
fn glob_dp_is_fast_and_ignore_reads_are_bounded() {
    let scratch = Scratch::new("deep2-glob");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let ws = scratch.path().join("ws");
    let mut deepest = ws.clone();
    for _ in 0..39 {
        deepest.push("a");
    }
    fs::create_dir_all(&deepest).unwrap();
    fs::write(deepest.join("a"), "leaf\n").unwrap();
    let pattern = format!("{}/b\n", ["**/a"; 12].join("/"));
    fs::write(ws.join(".gitignore"), pattern).unwrap();
    let policy = TrackedSetPolicy {
        base_tree: None,
        main_tree: None,
        extra_exclude_files: Vec::new(),
    };
    let started = Instant::now();
    let entries = store.scan_workspace_tree(&ws, &policy).unwrap();
    let elapsed = started.elapsed();
    // Exponential backtracking takes hours on 12 `**/a` segments; polynomial DP stays well under
    // 500ms even in unoptimized debug builds under heavy multi-shard CPU contention.
    assert!(
        elapsed < Duration::from_millis(500),
        "glob DP took {elapsed:?}"
    );
    assert!(entries.iter().any(|e| e.path.as_bytes().ends_with(b"/a")));

    let big_ws = scratch.path().join("big-ignore");
    fs::create_dir_all(&big_ws).unwrap();
    fs::write(big_ws.join(".gitignore"), vec![b'#'; (1 << 20) + 1]).unwrap();
    let err = store.scan_workspace_tree(&big_ws, &policy).unwrap_err();
    assert!(err.to_string().contains("exceeds"), "{err}");

    let attr_ws_store = CasMerkleStore::open(scratch.path().join("cas-attr")).unwrap();
    let (attr_blob, attr_size) = attr_ws_store
        .put_bytes_blob(&vec![b'#'; (1 << 20) + 1])
        .unwrap();
    let tree_with = |x: &[u8]| {
        let (blob, size) = attr_ws_store.put_bytes_blob(x).unwrap();
        attr_ws_store
            .put_tree_cached(
                &Tree::from_entries(vec![
                    TreeEntry::file(".gitattributes", &attr_blob, attr_size),
                    TreeEntry::file("x.txt", &blob, size),
                ])
                .unwrap(),
            )
            .unwrap()
    };
    let base = tree_with(b"base");
    let main = tree_with(b"main");
    let branch = tree_with(b"branch");
    let err = merge_trees(
        &attr_ws_store,
        &base,
        &main,
        &branch,
        &MergeOptions::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains(".gitattributes"), "{err}");
}

type MockCalls = Arc<Mutex<Vec<String>>>;

struct MockSocket {
    sock: std::path::PathBuf,
    stop: Arc<AtomicBool>,
    calls: MockCalls,
    handle: std::thread::JoinHandle<()>,
}

fn socket_scratch() -> Scratch {
    let base = std::env::temp_dir();
    let probe = base.join("sh-d2-1234567-0/h.sock");
    if probe.to_string_lossy().len() <= 100 {
        Scratch::new_in(&base, "sh-d2")
    } else {
        Scratch::new_in(Path::new("/tmp"), "sh-d2")
    }
}

fn mock_observe_only_socket(scratch: &Path) -> MockSocket {
    let sock = scratch.join("h.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (stop_t, calls_t) = (Arc::clone(&stop), Arc::clone(&calls));
    let handle = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((conn, _)) => {
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.is_empty() {
                        continue;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                    let method = req["method"].as_str().unwrap_or_default().to_string();
                    calls_t.lock().unwrap().push(method);
                    let reply = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "address": "t1",
                            "state": "live",
                            "labels": {"spawn.control": "observe_only"},
                        }
                    });
                    let mut conn = conn;
                    let _ = conn.write_all(format!("{reply}\n").as_bytes());
                    let _ = conn.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    MockSocket {
        sock,
        stop,
        calls,
        handle,
    }
}

#[test]
fn herdr_send_keys_guarded_rejects_observe_only() {
    let scratch = socket_scratch();
    let mock = mock_observe_only_socket(scratch.path());
    let keys = KeyChordSequence::from_legacy_keys(&["y"]).unwrap();
    let err = HerdrGlobalClient::at_socket(&mock.sock)
        .send_keys_guarded("t1", &keys, None)
        .unwrap_err();
    assert!(
        matches!(err, KeySendError::Terminal(ref inner) if inner.0.contains("observe_only")),
        "{err:?}"
    );
    let calls = mock.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|m| m == "terminal.get"), "{calls:?}");
    assert!(!calls.iter().any(|m| m == "terminal.keys"), "{calls:?}");
    mock.stop.store(true, Ordering::Relaxed);
    let _ = mock.handle.join();
}

#[test]
fn select_valid_checkpoint_rejects_malformed_digest_fields() {
    let scratch = Scratch::new("deep2-ckpt");
    let cas = spawn_cas::Store::open(scratch.path().join("cas")).unwrap();
    let snap = Digest::from_raw_sha256([1; 32]).to_string();
    let tree = Digest::from_raw_sha256([2; 32]).to_string();
    let candidate =
        |tree_digest: String, context: Option<&str>, tail: Option<&str>| CheckpointCandidate {
            turn_seq: Some(1),
            lease_epoch: None,
            snapshot_digest: snap.clone(),
            tree_digest,
            context_bundle_digest: context.map(str::to_string),
            transcript_tail_digest: tail.map(str::to_string),
            recorded_at_ms: 1,
        };
    for (cand, needle, raw) in [
        (
            candidate("bogus".into(), None, None),
            "tree digest",
            "bogus",
        ),
        (
            candidate(tree.clone(), Some("bad-ctx"), None),
            "context_bundle_digest",
            "bad-ctx",
        ),
        (
            candidate(tree.clone(), None, Some("bad-tail")),
            "transcript_tail_digest",
            "bad-tail",
        ),
    ] {
        let selection = select_valid_checkpoint(&cas, &[cand]);
        let CheckpointSelection::NoneValid { damaged } = selection else {
            panic!("malformed digest candidate was not skipped: {selection:?}");
        };
        assert_eq!(damaged.len(), 1);
        match &damaged[0].integrity {
            CheckpointIntegrity::Unrecoverable {
                reason,
                corrupted_digests,
                ..
            } => {
                assert!(reason.contains(needle), "{reason}");
                assert_eq!(corrupted_digests, &vec![raw.to_string()]);
            }
            other => panic!("unexpected integrity: {other:?}"),
        }
    }
}

#[test]
fn lock_file_does_not_follow_symlink() {
    let scratch = Scratch::new("deep2-lock");
    let root = scratch.path().join("ws");
    fs::create_dir_all(&root).unwrap();
    let root = fs::canonicalize(&root).unwrap();
    let victim = scratch.path().join("victim.txt");
    fs::write(&victim, "keep-me").unwrap();
    let locks = root.join(".d6/locks");
    fs::create_dir_all(&locks).unwrap();
    std::os::unix::fs::symlink(&victim, locks.join("main.lock")).unwrap();
    let cas = Arc::new(CasMerkleStore::open(scratch.path().join("cas")).unwrap());
    let ledger = Arc::new(InMemoryRefLedger::new());
    let ws = D6Workspace::new("proj", &root, cas, ledger, 100 << 20);
    let err = ws
        .fast_forward_branch("main", "deadbeef", None, &|| Ok(()))
        .unwrap_err();
    assert!(matches!(
        err,
        spawn_core::port::WorkspaceError::Unavailable(_)
    ));
    assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
}

#[test]
fn checkpoint_excludes_engine_runtime_worktree_subdir() {
    let scratch = Scratch::new("deep2-ckpt-rt");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let ledger = InMemoryRefLedger::new();
    let ws = scratch.path().join("ws");
    fs::create_dir_all(ws.join(".claude/worktrees/foo")).unwrap();
    fs::write(ws.join("normal.txt"), "ok\n").unwrap();
    fs::write(ws.join(".claude/worktrees/base.txt"), "base\n").unwrap();
    fs::write(ws.join(".claude/worktrees/foo/scratch.txt"), "tmp\n").unwrap();
    let (blob, size) = store.put_bytes_blob(b"base\n").unwrap();
    let base_tree = store
        .cas()
        .apply_tree_mutations(
            &empty_tree_digest(),
            &[TreeMutation::Upsert {
                path: vec![
                    b".claude".to_vec(),
                    b"worktrees".to_vec(),
                    b"base.txt".to_vec(),
                ],
                kind: TreeEntryKind::File,
                id: blob.as_bytes(),
                size,
            }],
        )
        .unwrap();
    let cp = capture_verifiable_checkpoint(
        &store,
        &ledger,
        &CaptureCheckpointRequest {
            project: "proj",
            ref_name: "agent/t1",
            ref_kind: spawn_host::D6RefKind::Branch,
            workspace_dir: &ws,
            base_snapshot: None,
            base_tree: Some(&base_tree),
            main_tree: None,
            expected_ref: None,
            actor: CommitActor::Human { id: "u".into() },
            message: "cp".into(),
            task_context: CheckpointTaskContext {
                task_id: Some(1),
                mission_id: None,
                goal: "g".into(),
                constraints: vec![],
                data_boundary: None,
                engine: None,
                model: None,
            },
            verification_progress: vec![],
            max_file_bytes: None,
            now_ms: 1_700_000_000_000,
        },
    )
    .unwrap();
    assert!(
        cp.manifest.excluded.iter().any(|e| {
            e.path == ".claude/worktrees/foo"
                && matches!(e.reason, CheckpointExclusionReason::EngineRuntime {})
        }),
        "{:?}",
        cp.manifest.excluded
    );
}

#[test]
fn herdr_discovery_sanitizes_osc_titles_and_credentials() {
    let scratch = socket_scratch();
    let sock = scratch.path().join("title.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_t = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let mut reader = BufReader::new(conn.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.is_empty() {
                        continue;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                    let reply = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "terminals": [{
                            "address": "t1",
                            "state": "exited",
                            "exit_code": 0,
                            "reason": null,
                            "labels": {},
                            "cwd": "/ws",
                            "title": "\u{1b}]52;c;Y2xpcA==\u{7} sk-ant-0123456789abcdef\u{9b}",
                            "argv": [],
                            "cols": 80,
                            "rows": 24,
                            "turn": 0,
                            "keep": false
                        }] }
                    });
                    let _ = conn.write_all(format!("{reply}\n").as_bytes());
                    let _ = conn.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    });
    let found = HerdrGlobalClient::at_socket(&sock)
        .discover_scoped(false, spawn_host::herdr_global::DiscoveryScope::All)
        .expect("discover");
    assert_eq!(found.len(), 1);
    let title = &found[0].title;
    assert!(title.contains("[redacted]"), "{title}");
    assert!(
        !title.contains("sk-ant-")
            && !title.contains("52;c")
            && !title.contains('\u{1b}')
            && !title.contains('\u{9b}'),
        "{title}"
    );
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

fn deep_capture_request<'a>(
    ws: &'a Path,
    task_context: &'a CheckpointTaskContext,
) -> CaptureCheckpointRequest<'a> {
    CaptureCheckpointRequest {
        project: "proj",
        ref_name: "agent/t1",
        ref_kind: spawn_host::D6RefKind::Branch,
        workspace_dir: ws,
        base_snapshot: None,
        base_tree: None,
        main_tree: None,
        expected_ref: None,
        actor: CommitActor::Human { id: "u".into() },
        message: "cp".into(),
        task_context: task_context.clone(),
        verification_progress: vec![],
        max_file_bytes: None,
        now_ms: 1_700_000_000_000,
    }
}

#[test]
fn checkpoint_capture_accepts_leaf_at_exact_max_tree_depth() {
    let scratch = Scratch::new("deep2-ckpt-max-depth");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let ledger = InMemoryRefLedger::new();
    let ws = scratch.path().join("ws");
    let mut dir = ws.clone();
    for _ in 0..spawn_cas::MAX_TREE_DEPTH {
        dir = dir.join("d");
    }
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("leaf.txt"), "ok\n").unwrap();
    let task_context = CheckpointTaskContext {
        task_id: Some(1),
        mission_id: None,
        goal: "g".into(),
        constraints: vec![],
        data_boundary: None,
        engine: None,
        model: None,
    };
    let cp =
        capture_verifiable_checkpoint(&store, &ledger, &deep_capture_request(&ws, &task_context))
            .expect("leaf at MAX_TREE_DEPTH directories deep must be accepted");
    assert!(
        cp.manifest
            .untracked_included
            .iter()
            .any(|f| f.path.ends_with("/leaf.txt")),
        "{:?}",
        cp.manifest.untracked_included
    );
}

#[test]
fn checkpoint_capture_fails_closed_on_deep_ignored_directory() {
    let scratch = Scratch::new("deep2-ckpt-ignored-depth");
    let store = CasMerkleStore::open(scratch.path().join("cas")).unwrap();
    let ledger = InMemoryRefLedger::new();
    let ws = scratch.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join(".gitignore"), "ignored/\n").unwrap();
    let mut dir = ws.join("ignored");
    for _ in 0..=(spawn_cas::MAX_TREE_DEPTH + 1) {
        dir = dir.join("d");
    }
    fs::create_dir_all(&dir).unwrap();
    let task_context = CheckpointTaskContext {
        task_id: Some(1),
        mission_id: None,
        goal: "g".into(),
        constraints: vec![],
        data_boundary: None,
        engine: None,
        model: None,
    };
    let err =
        capture_verifiable_checkpoint(&store, &ledger, &deep_capture_request(&ws, &task_context))
            .expect_err("deep ignored directories must fail closed");
    assert!(err.to_string().contains("depth exceeds maximum"), "{err}");
}
