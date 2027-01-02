//! Black-box contract matrix for D6 workspaces: `LocalWorkspaceStore` &
//! `D6Workspace` lifecycle (claim, mount, commit, runtime-file exclusion,
//! set-aside, unmount, merge_base), canonical ledger semantics, 3-way Merkle
//! merge + conflict prediction, verifiable checkpoints, and live PG ref ledger.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spawn_cas::{CommitActor, Digest, GitOid, Tree, TreeEntry, empty_tree_digest};
use spawn_core::id::BranchName;
use spawn_core::port::{
    BaseMerge, Branch, Commit, MOUNT_CANCELLED, SetAside, UNMOUNT_IN_USE, WorkspaceError,
    WorkspaceStore,
};
use spawn_host::{
    CaptureCheckpointRequest, CasMerkleStore, CheckpointCandidate, CheckpointTaskContext,
    D6RefKind, D6StoreOptions, D6Workspace, InMemoryRefLedger, LocalWorkspaceStore, MergeOptions,
    PublishRequest, RefLedger, SET_ASIDE_WAITS, Scratch, WorkspaceBackend,
    capture_verifiable_checkpoint, fork_branch_from_checkpoint, format_commit_body, merge_trees,
    predict_conflicts, rollback_branch_non_destructive, run_checkpoint_restore_drill,
    verify_checkpoint_migration_ready,
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{PostgresStore, RefKind};

fn branch(name: &str) -> BranchName {
    BranchName::new(name).unwrap()
}

fn seed_store(root: &Path, project: &str) -> LocalWorkspaceStore {
    let cas = Arc::new(CasMerkleStore::open(root.join(".d6/cas")).unwrap());
    let ledger = Arc::new(InMemoryRefLedger::new());
    let (b_readme, s_readme) = cas.put_bytes_blob(b"base\nline2\n").unwrap();
    let (b_lib, s_lib) = cas.put_bytes_blob(b"pub fn lib() {}\n").unwrap();
    let src = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file("lib.rs", &b_lib, s_lib)]).unwrap(),
        )
        .unwrap();
    let tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file("README", &b_readme, s_readme),
                TreeEntry::dir("src", &src),
            ])
            .unwrap(),
        )
        .unwrap();
    let body = format_commit_body("t <t@l> 1000 +0000", "t <t@l> 1000 +0000", "seed\n");
    cas.publish_snapshot(
        ledger.as_ref(),
        &PublishRequest {
            project,
            ref_name: "main",
            kind: D6RefKind::Main,
            expected_ref: None,
            tree: &tree,
            parents: &[],
            commit_body: &body,
            created_at_ms: 1_000_000,
            reason: "seed",
            landing_task_id: None,
        },
    )
    .unwrap();
    LocalWorkspaceStore::d6(
        project,
        root,
        D6StoreOptions::new(cas, ledger, spawn_host::DEFAULT_MAX_FILE_BYTES),
    )
}

fn advance_main_and_merge(store: &LocalWorkspaceStore, b: &BranchName) {
    let ws2 = store.mount(b).unwrap();
    fs::write(PathBuf::from(ws2.path()).join("branch_only.txt"), "b\n").unwrap();
    store.commit(&ws2, "branch work").unwrap();
    let d6 = store.d6_workspace();
    let main_snap = d6.main_snapshot().unwrap().unwrap();
    let (mb, ms) = d6.store().put_bytes_blob(b"main\n").unwrap();
    let new_main_tree = d6
        .store()
        .cas()
        .apply_tree_mutations(
            &main_snap.tree,
            &[spawn_cas::TreeMutation::Upsert {
                path: vec![b"main_only.txt".to_vec()],
                kind: spawn_cas::TreeEntryKind::File,
                id: mb.as_bytes(),
                size: ms,
            }],
        )
        .unwrap();
    d6.store()
        .publish_snapshot(
            d6.ledger(),
            &PublishRequest {
                project: "proj-life",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: Some(&main_snap.id),
                tree: &new_main_tree,
                parents: std::slice::from_ref(&main_snap.id),
                commit_body: &format_commit_body(
                    "t <t@l> 2000 +0000",
                    "t <t@l> 2000 +0000",
                    "advance\n",
                ),
                created_at_ms: 2_000_000,
                reason: "advance",
                landing_task_id: Some(1),
            },
        )
        .unwrap();
    assert!(matches!(
        store.merge_base(&ws2).unwrap(),
        BaseMerge::Merged { .. }
    ));
    assert!(PathBuf::from(ws2.path()).join("main_only.txt").is_file());
    assert!(PathBuf::from(ws2.path()).join("branch_only.txt").is_file());
}

fn verify_verifiable_checkpoints(
    store: &CasMerkleStore,
    ledger: &InMemoryRefLedger,
    scratch: &Scratch,
) {
    let ws = scratch.join("ws");
    fs::create_dir_all(ws.join("target")).unwrap();
    fs::write(ws.join("src.rs"), "fn main(){}\n").unwrap();
    fs::write(ws.join(".env"), "SECRET=1\n").unwrap();
    fs::write(ws.join("target/a.o"), b"bin").unwrap();
    let cp = capture_verifiable_checkpoint(
        store,
        ledger,
        &CaptureCheckpointRequest {
            project: "spawn",
            ref_name: "agent/t1",
            ref_kind: D6RefKind::Branch,
            workspace_dir: &ws,
            base_snapshot: None,
            base_tree: None,
            main_tree: None,
            expected_ref: None,
            actor: CommitActor::Human { id: "u".into() },
            message: "cp1".into(),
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
    assert!(cp.manifest.excluded.iter().any(|e| e.path == ".env"));
    let snap_d = Digest::parse(&cp.snapshot_digest).unwrap();
    let tree_d = Digest::parse(&cp.tree_digest).unwrap();
    let ctx_d = Digest::parse(&cp.context_bundle_digest).unwrap();
    assert!(
        verify_checkpoint_migration_ready(store.cas(), &snap_d, Some(&tree_d), Some(&ctx_d), None)
            .is_migration_allowed()
    );
    let cand = [CheckpointCandidate {
        turn_seq: Some(1),
        lease_epoch: Some(1),
        snapshot_digest: cp.snapshot_digest,
        tree_digest: cp.tree_digest,
        context_bundle_digest: Some(cp.context_bundle_digest),
        transcript_tail_digest: None,
        recorded_at_ms: 1_700_000_000_000,
    }];
    assert!(fork_branch_from_checkpoint(store, ledger, "spawn", "agent/fork", &cand).is_ok());
    assert!(
        rollback_branch_non_destructive(
            store,
            ledger,
            "spawn",
            "agent/t1",
            &cand,
            &CommitActor::Human { id: "u".into() },
            1_700_000_002_000
        )
        .is_ok()
    );
    let drill = run_checkpoint_restore_drill(store, &cand, &scratch.join("drill")).unwrap();
    assert!(drill.materialized.is_clean());
}

#[test]
fn d6_workspace_lifecycle_runtime_files_merge_and_claim_contract() {
    let scratch = Scratch::new("d6-life");
    let store = seed_store(&scratch.join("root"), "proj-life");
    assert_eq!(
        (store.backend().name(), store.backend()),
        ("d6", WorkspaceBackend::D6)
    );
    assert!(store.claim().is_ok());
    for retired in ["auto", "git", "cow", "overlay", "d6-shadow", "zfs"] {
        assert_eq!(WorkspaceBackend::parse(retired), None);
    }

    let b = branch("agent-1");
    assert!(matches!(
        store.ensure_branch(&b, None).unwrap(),
        Branch::Created(_)
    ));
    assert!(matches!(
        store.mount_when(&b, &|| Err("cancel".into())),
        Err(WorkspaceError::Refused { code, .. }) if code == MOUNT_CANCELLED
    ));

    let ws = store.mount_when(&b, &|| Ok(())).unwrap();
    assert!(store.is_mounted(&ws) && store.hold(&ws).is_some());
    let view = PathBuf::from(ws.path());
    assert_eq!(
        fs::read_to_string(view.join("README")).unwrap(),
        "base\nline2\n"
    );

    // Engine runtime files (.claude/settings.local.json) are excluded from commits.
    fs::write(view.join("work.txt"), "hello\n").unwrap();
    fs::create_dir_all(view.join(".claude")).unwrap();
    fs::write(view.join(".claude/settings.local.json"), "{}\n").unwrap();
    assert!(matches!(
        store.commit(&ws, "work").unwrap(),
        Commit::Created(_)
    ));
    let head_snap = store
        .d6_workspace()
        .resolve_snapshot(store.branch_head(&b).unwrap().unwrap().as_str())
        .unwrap();
    let flat = store
        .d6_workspace()
        .store()
        .flatten_tree(&head_snap.tree)
        .unwrap();
    assert!(
        flat.contains_key(b"work.txt".as_slice())
            && !flat.contains_key(b".claude/settings.local.json".as_slice())
    );

    // Set-aside waits gate + successful set-aside resets working tree cleanly.
    fs::write(view.join("extra.txt"), "wip\n").unwrap();
    assert!(matches!(
        store.set_aside_when(&b, None, "set aside", &|| Err("busy".into())),
        Err(WorkspaceError::Refused { code, .. }) if code == SET_ASIDE_WAITS
    ));
    assert!(matches!(
        store
            .set_aside_when(&b, None, "set aside", &|| Ok(()))
            .unwrap(),
        SetAside::Created { .. }
    ));
    assert!(!view.join("extra.txt").exists());

    // Unmount respects in-use gate, then unmounts cleanly and remounts.
    assert!(matches!(
        store.unmount_when(&ws, &|| Err(WorkspaceError::Refused { code: UNMOUNT_IN_USE.into(), message: "busy".into() })),
        Err(WorkspaceError::Refused { code, .. }) if code == UNMOUNT_IN_USE
    ));
    store.unmount_when(&ws, &|| Ok(())).unwrap();
    assert!(!store.is_mounted(&ws));
    advance_main_and_merge(&store, &b);
}

#[test]
fn merkle_merge_conflicts_canonical_ledger_and_verifiable_checkpoints() {
    let scratch = Scratch::new("d6-merge-ckpt");
    let store = CasMerkleStore::open(scratch.join("cas")).unwrap();
    let empty = empty_tree_digest();
    let mk_tree = |entries: &[(&str, &[u8])]| -> Digest {
        let mut muts = Vec::new();
        for (p, data) in entries {
            let (d, sz) = store.put_bytes_blob(data).unwrap();
            muts.push(spawn_cas::TreeMutation::Upsert {
                path: p.split('/').map(|s| s.as_bytes().to_vec()).collect(),
                kind: spawn_cas::TreeEntryKind::File,
                id: d.as_bytes(),
                size: sz,
            });
        }
        store.cas().apply_tree_mutations(&empty, &muts).unwrap()
    };

    // Disjoint 3-way merge succeeds cleanly; overlapping edit on same line reports conflict.
    let base = mk_tree(&[("a.txt", b"line1\nline2\n")]);
    let ours_ok = mk_tree(&[("a.txt", b"line1\nline2\n"), ("o.txt", b"o\n")]);
    let theirs_ok = mk_tree(&[("a.txt", b"line1\nline2\n"), ("t.txt", b"t\n")]);
    let clean = merge_trees(
        &store,
        &base,
        &ours_ok,
        &theirs_ok,
        &MergeOptions::default(),
    )
    .unwrap();
    assert!(clean.conflicts.is_empty());

    let ours_c = mk_tree(&[("a.txt", b"ours\nline2\n")]);
    let theirs_c = mk_tree(&[("a.txt", b"theirs\nline2\n")]);
    let conf = merge_trees(&store, &base, &ours_c, &theirs_c, &MergeOptions::default()).unwrap();
    assert!(!conf.conflicts.is_empty());
    assert!(
        !predict_conflicts(&store, &base, &ours_c, &theirs_c, &MergeOptions::default())
            .unwrap()
            .is_empty()
    );

    // Canonical ledger semantics: same (git_oid, tree, parents) returns canonical id; conflict refused.
    let ledger = InMemoryRefLedger::new();
    let (d1, d2, t1) = (
        Digest::from_raw_sha256([0x11; 32]),
        Digest::from_raw_sha256([0x12; 32]),
        Digest::from_raw_sha256([0x22; 32]),
    );
    let oid = GitOid::parse_hex(&"a".repeat(40)).unwrap();
    assert_eq!(
        ledger
            .record_snapshot(&d1, &oid, &t1, &[], "p1", 1000)
            .unwrap(),
        d1
    );
    assert_eq!(
        ledger
            .record_snapshot(&d2, &oid, &t1, &[], "p2", 2000)
            .unwrap(),
        d1
    );
    assert!(
        ledger
            .record_snapshot(
                &d2,
                &oid,
                &Digest::from_raw_sha256([0x33; 32]),
                &[],
                "p1",
                2000
            )
            .is_err()
    );

    verify_verifiable_checkpoints(&store, &ledger, &scratch);
}

#[test]
fn d6_workspace_live_pg_ledger_smoke() {
    let schema = Arc::new(TestSchema::new("d6_ws_pg"));
    let pg: PostgresStore = schema.store();
    let scratch = Scratch::new("d6-pg");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).unwrap());
    let (b, sz) = cas.put_bytes_blob(b"pg-backed\n").unwrap();
    let tree = cas
        .put_tree_cached(&Tree::from_entries(vec![TreeEntry::file("hello.txt", &b, sz)]).unwrap())
        .unwrap();
    let snap = spawn_cas::Snapshot {
        tree: tree.clone(),
        parents: vec![],
        commit_body: format_commit_body("t <t@l> 1 +0000", "t <t@l> 1 +0000", "pg seed\n"),
    };
    let snap_d = cas.cas().put_merkle_snapshot(&snap).unwrap();
    let mut cache = spawn_cas::GitOidCache::new();
    let git_oid = spawn_cas::project_snapshot_oid(cas.cas(), &snap, &[], &mut cache).unwrap();
    let recorded = pg
        .record_snapshot(
            &snap_d.to_string(),
            &git_oid.to_hex(),
            &tree.to_string(),
            &[],
            "pg-proj",
            1000,
        )
        .unwrap();
    assert_eq!(recorded, snap_d.to_string());
    assert!(
        pg.cas_ref("pg-proj", "main", RefKind::Main, None, &recorded, "seed")
            .is_err()
    );
    let seq = pg
        .cas_ref(
            "pg-proj",
            "agent-1",
            RefKind::Branch,
            None,
            &recorded,
            "seed",
        )
        .unwrap();
    assert!(seq >= 1);
    let _ = D6Workspace::new(
        "pg-proj",
        scratch.join("root"),
        cas,
        Arc::new(InMemoryRefLedger::new()),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    );
}

#[test]
fn merge_and_set_aside_sweep_write_temps() {
    let scratch = Scratch::new("d6-temps");
    let store = seed_store(&scratch.join("root"), "proj-temps");
    let b = branch("agent-temps");
    store.ensure_branch(&b, None).unwrap();
    let ws = store.mount(&b).unwrap();
    let view = PathBuf::from(ws.path());
    fs::write(view.join("README"), "branch\n").unwrap();
    fs::create_dir_all(view.join("src")).unwrap();
    fs::write(view.join("src/new.rs"), "new\n").unwrap();
    store.commit(&ws, "branch work").unwrap();
    let d6 = store.d6_workspace();
    let main_snap = d6.main_snapshot().unwrap().unwrap();
    let (mb, ms) = d6.store().put_bytes_blob(b"main\n").unwrap();
    let new_main_tree = d6
        .store()
        .cas()
        .apply_tree_mutations(
            &main_snap.tree,
            &[
                spawn_cas::TreeMutation::Upsert {
                    path: vec![b"main_only.txt".to_vec()],
                    kind: spawn_cas::TreeEntryKind::File,
                    id: mb.as_bytes(),
                    size: ms,
                },
                spawn_cas::TreeMutation::Upsert {
                    path: vec![b"src".to_vec(), b"main.rs".to_vec()],
                    kind: spawn_cas::TreeEntryKind::File,
                    id: mb.as_bytes(),
                    size: ms,
                },
            ],
        )
        .unwrap();
    d6.store()
        .publish_snapshot(
            d6.ledger(),
            &PublishRequest {
                project: "proj-temps",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: Some(&main_snap.id),
                tree: &new_main_tree,
                parents: std::slice::from_ref(&main_snap.id),
                commit_body: &format_commit_body(
                    "t <t@l> 2000 +0000",
                    "t <t@l> 2000 +0000",
                    "advance\n",
                ),
                created_at_ms: 2_000_000,
                reason: "advance",
                landing_task_id: Some(1),
            },
        )
        .unwrap();
    fs::write(view.join(".spawn-d6-tmp-stale-0"), b"old").unwrap();
    fs::write(view.join("src/.spawn-d6-tmp-stale-1"), b"old").unwrap();
    assert!(matches!(
        store.merge_base(&ws).unwrap(),
        BaseMerge::Merged { .. }
    ));
    assert!(!view.join(".spawn-d6-tmp-stale-0").exists());
    assert!(!view.join("src/.spawn-d6-tmp-stale-1").exists());
    fs::write(view.join(".spawn-d6-tmp-stale-2"), b"old").unwrap();
    fs::write(view.join("src/.spawn-d6-tmp-stale-3"), b"old").unwrap();
    assert!(matches!(
        store.set_aside(&b, None, "set aside").unwrap(),
        SetAside::Created { .. }
    ));
    assert!(!view.join(".spawn-d6-tmp-stale-2").exists());
    assert!(!view.join("src/.spawn-d6-tmp-stale-3").exists());
}

#[test]
fn reflink_probe_does_not_follow_preexisting_symlinks() {
    use spawn_host::reflink_supported;
    let dir = std::env::temp_dir().join(format!(
        "spawn-reflink-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let victim = dir.join("victim.txt");
    fs::write(&victim, b"keep-me").unwrap();
    let pid = std::process::id();
    for seq in 0..1024 {
        let _ =
            std::os::unix::fs::symlink(&victim, dir.join(format!(".reflink-probe-{pid}-{seq}")));
    }
    let _ = reflink_supported(&dir);
    assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
    let _ = fs::remove_dir_all(&dir);
}
