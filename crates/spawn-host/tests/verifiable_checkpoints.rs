//! Reproducible acceptance tests for Issue #736:
//! - Pre-commit snapshot of tracked diffs, allowed untracked files, task context,
//!   and verification progress into D6 CAS.
//! - Strict exclusion of credentials (paths + inline secret material), caches
//!   (`CACHEDIR.TAG`, `node_modules`, `__pycache__`), and build artifacts (`target`, `dist`, `*.o`).
//! - Pre-migration and destination-host per-file SHA-256 verification.
//! - Honest partial/unrecoverable reporting on missing or corrupted objects.
//! - Non-destructive fork, non-destructive rollback preserving newer commits,
//!   corruption fallback to the previous valid checkpoint, and isolated restore drills.

use std::fs;
use std::path::Path;

use spawn_cas::{CommitActor, Digest, empty_tree_digest};
use spawn_host::{
    CaptureCheckpointRequest, CapturedVerifiableCheckpoint, CasMerkleStore, CheckpointCandidate,
    CheckpointExclusionReason, CheckpointIntegrity, CheckpointSelection, CheckpointTaskContext,
    D6RefKind, InMemoryRefLedger, RefLedger, Scratch, TrackedDiffKind, VerificationProgressItem,
    VerificationStepStatus, capture_verifiable_checkpoint, fork_branch_from_checkpoint,
    rollback_branch_non_destructive, run_checkpoint_restore_drill, select_valid_checkpoint,
    verify_checkpoint_migration_ready, verify_materialized_workspace,
};

fn actor() -> CommitActor {
    CommitActor::Human {
        id: "spawn-test".to_string(),
    }
}

fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, bytes).expect("write test file");
}

fn capture_step(
    store: &CasMerkleStore,
    ledger: &InMemoryRefLedger,
    ws: &Path,
    prev: Option<(&Digest, &Digest)>,
    goal: &str,
    progress: Vec<VerificationProgressItem>,
) -> CapturedVerifiableCheckpoint {
    capture_verifiable_checkpoint(
        store,
        ledger,
        &CaptureCheckpointRequest {
            project: "spawn",
            ref_name: "agent/t1",
            ref_kind: D6RefKind::Branch,
            workspace_dir: ws,
            base_snapshot: prev.map(|(s, _)| s),
            base_tree: prev.map(|(_, t)| t),
            main_tree: prev.map(|(_, t)| t),
            expected_ref: prev.map(|(s, _)| s),
            actor: actor(),
            message: goal.to_string(),
            task_context: CheckpointTaskContext {
                task_id: Some(736),
                mission_id: Some("m-736".to_string()),
                goal: goal.to_string(),
                constraints: vec!["exclude credentials".to_string()],
                data_boundary: Some("c0:spawn".to_string()),
                engine: Some("claude".to_string()),
                model: Some("claude-sonnet-4-6".to_string()),
            },
            verification_progress: progress,
            max_file_bytes: None,
            now_ms: 1_700_000_000_000,
        },
    )
    .expect("capture checkpoint")
}

fn populate_excluded_files(ws: &Path) {
    write_file(ws, ".env", b"DATABASE_URL=postgres://u:p@host/db\n");
    write_file(
        ws,
        "keys/server.pem",
        b"-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----\n",
    );
    write_file(
        ws,
        ".aws/credentials",
        b"[default]\naws_access_key_id=AKIAIOSFODNN7EXAMPLE\n",
    );
    write_file(
        ws,
        "notes_with_token.txt",
        b"token=ghp_1234567890abcdef1234567890abcdef1234\n",
    );
    write_file(ws, "target/debug/bin", b"\x7fELF");
    write_file(ws, "Target/MixedCase/out.bin", b"mixed-case-artifact");
    write_file(ws, "node_modules/pkg/index.js", b"module.exports = 1;");
    write_file(ws, "dist/bundle.js", b"console.log(1);");
    write_file(ws, "src/temp.o", b"object-bytes");
    write_file(
        ws,
        "binary_with_key.dat",
        b"\xff\xfe-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----\n",
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink("/home/user/.ssh/id_rsa", ws.join("ssh_key_link"))
        .expect("create credential symlink");
    write_file(
        ws,
        "custom_cache/CACHEDIR.TAG",
        b"Signature: 8a477f597d28d172789f06886806bc55\n# cache dir\n",
    );
    write_file(ws, "custom_cache/data.bin", b"cached-data");
}

#[test]
fn pre_commit_checkpoint_captures_diffs_untracked_context_and_excludes_secrets_and_caches() {
    let tmp = Scratch::new("verifiable-ckpt-1");
    let cas_root = tmp.path().join("cas");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("ws dir");

    let store = CasMerkleStore::open(&cas_root).expect("open cas");
    let ledger = InMemoryRefLedger::new();

    write_file(&ws, "src/lib.rs", b"pub fn answer() -> u32 { 41 }\n");
    write_file(&ws, "README.md", b"# baseline\n");
    let base = capture_step(&store, &ledger, &ws, None, "Initialize baseline", vec![]);
    let base_snap = Digest::parse(&base.snapshot_digest).expect("base snap");
    let base_tree = Digest::parse(&base.tree_digest).expect("base tree");

    write_file(&ws, "src/lib.rs", b"pub fn answer() -> u32 { 42 }\n");
    fs::remove_file(ws.join("README.md")).expect("delete tracked file");
    write_file(&ws, "src/new_helper.rs", b"pub const VERSION: u32 = 1;\n");
    populate_excluded_files(&ws);

    let progress = vec![
        VerificationProgressItem {
            name: "unit:answer".to_string(),
            status: VerificationStepStatus::Passed {},
            evidence_digest: None,
        },
        VerificationProgressItem {
            name: "e2e:failover".to_string(),
            status: VerificationStepStatus::Pending {},
            evidence_digest: None,
        },
    ];
    let ckpt = capture_step(
        &store,
        &ledger,
        &ws,
        Some((&base_snap, &base_tree)),
        "Implement verifiable workspace checkpoints",
        progress,
    );

    assert!(ckpt.verification.is_migration_allowed());
    assert_eq!(ckpt.manifest.verification_progress.len(), 2);
    assert!(
        ckpt.manifest
            .tracked_diffs
            .iter()
            .any(|d| d.path == "src/lib.rs" && d.change == TrackedDiffKind::Modified {})
    );
    assert!(ckpt.manifest.tracked_diffs.iter().any(|d| {
        d.path == "README.md" && d.change == TrackedDiffKind::Deleted {} && d.new_digest.is_none()
    }));
    assert_eq!(ckpt.manifest.untracked_included.len(), 1);
    assert_eq!(
        ckpt.manifest.untracked_included[0].path,
        "src/new_helper.rs"
    );

    let tree_digest = Digest::parse(&ckpt.tree_digest).expect("tree digest");
    let flat = store.flatten_tree(&tree_digest).expect("flatten");
    let tree_paths: Vec<String> = flat
        .keys()
        .map(|k| String::from_utf8_lossy(k).to_string())
        .collect();
    assert_eq!(tree_paths, vec!["src/lib.rs", "src/new_helper.rs"]);
    assert!(
        ckpt.manifest.excluded.iter().any(|e| {
            e.path == ".env" && e.reason == CheckpointExclusionReason::CredentialPath {}
        })
    );
    assert!(ckpt.manifest.excluded.iter().any(|e| {
        e.path == "notes_with_token.txt"
            && e.reason == CheckpointExclusionReason::CredentialContent {}
    }));
    assert!(ckpt.manifest.excluded.iter().any(|e| {
        e.path == "custom_cache" && e.reason == CheckpointExclusionReason::BuildCache {}
    }));
    assert!(ckpt.manifest.excluded.iter().any(|e| {
        e.path == "target" && e.reason == CheckpointExclusionReason::BuildArtifact {}
    }));
    assert!(ckpt.manifest.excluded.iter().any(|e| {
        e.path == "Target" && e.reason == CheckpointExclusionReason::BuildArtifact {}
    }));
    assert!(ckpt.manifest.excluded.iter().any(|e| {
        e.path == "binary_with_key.dat"
            && e.reason == CheckpointExclusionReason::CredentialContent {}
    }));
    #[cfg(unix)]
    assert!(ckpt.manifest.excluded.iter().any(|e| {
        e.path == "ssh_key_link" && e.reason == CheckpointExclusionReason::CredentialPath {}
    }));

    let new_host_dir = tmp.path().join("new-host");
    fs::create_dir_all(&new_host_dir).expect("new host dir");
    store
        .materialize_tree(&tree_digest, &new_host_dir, None, None)
        .expect("materialize");
    let verified = verify_materialized_workspace(store.cas(), &tree_digest, &new_host_dir)
        .expect("verify materialized");
    assert!(verified.is_clean());
    assert_eq!(verified.verified_files, 2);

    assert_tampered_disk_and_bad_context_rejected(
        &store,
        &ckpt,
        &tree_digest,
        &new_host_dir,
        tmp.path(),
    );
}

fn assert_tampered_disk_and_bad_context_rejected(
    store: &CasMerkleStore,
    ckpt: &CapturedVerifiableCheckpoint,
    tree_digest: &Digest,
    new_host_dir: &Path,
    tmp_root: &Path,
) {
    // Replacing a regular file on disk with a symlink must fail verification.
    #[cfg(unix)]
    {
        let target_file = new_host_dir.join("src/new_helper.rs");
        let decoy = tmp_root.join("decoy.rs");
        fs::write(&decoy, b"pub const VERSION: u32 = 1;\n").expect("write decoy");
        fs::remove_file(&target_file).expect("remove real file");
        std::os::unix::fs::symlink(&decoy, &target_file).expect("symlink decoy");
        let tampered = verify_materialized_workspace(store.cas(), tree_digest, new_host_dir)
            .expect("verify tampered");
        assert!(!tampered.is_clean());
        assert_eq!(tampered.mismatched_files, vec!["src/new_helper.rs"]);
    }

    // Malformed context bundle JSON must block migration even when blob SHA-256 is intact.
    let bad_ctx = store
        .cas()
        .put_bytes(spawn_cas::NS_BLOB, b"{not-a-manifest}")
        .expect("put bad ctx");
    let snap_digest = Digest::parse(&ckpt.snapshot_digest).expect("snap");
    let bad_ctx_ver = verify_checkpoint_migration_ready(
        store.cas(),
        &snap_digest,
        Some(tree_digest),
        Some(&bad_ctx),
        None,
    );
    assert!(!bad_ctx_ver.is_migration_allowed());
    assert!(matches!(
        &bad_ctx_ver.integrity,
        CheckpointIntegrity::Partial {
            corrupted_digests,
            affected_paths,
            ..
        } if corrupted_digests == &vec![bad_ctx.to_string()]
            && affected_paths == &vec!["<context_bundle>".to_string()]
    ));
}

fn corrupt_blob_on_disk(store: &CasMerkleStore, digest: &Digest) {
    let obj_path = store.cas().object_path(digest);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&obj_path).expect("meta").permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&obj_path, perms).expect("chmod");
    }
    fs::write(&obj_path, b"CORRUPTED_BYTES").expect("corrupt blob");
}

fn to_candidate(
    ckpt: &CapturedVerifiableCheckpoint,
    turn_seq: u64,
    at_ms: i64,
) -> CheckpointCandidate {
    CheckpointCandidate {
        turn_seq: Some(turn_seq),
        lease_epoch: Some(1),
        snapshot_digest: ckpt.snapshot_digest.clone(),
        tree_digest: ckpt.tree_digest.clone(),
        context_bundle_digest: Some(ckpt.context_bundle_digest.clone()),
        transcript_tail_digest: None,
        recorded_at_ms: at_ms,
    }
}

#[test]
fn corruption_blocks_migration_reports_honest_scope_and_falls_back_to_previous_valid_checkpoint() {
    let tmp = Scratch::new("verifiable-ckpt-2");
    let cas_root = tmp.path().join("cas");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("ws dir");

    let store = CasMerkleStore::open(&cas_root).expect("open cas");
    let ledger = InMemoryRefLedger::new();

    write_file(&ws, "src/app.rs", b"pub fn v() -> u32 { 1 }\n");
    let ckpt1 = capture_step(&store, &ledger, &ws, None, "v1", vec![]);
    let snap1 = Digest::parse(&ckpt1.snapshot_digest).expect("snap1");
    let tree1 = Digest::parse(&ckpt1.tree_digest).expect("tree1");

    write_file(&ws, "src/app.rs", b"pub fn v() -> u32 { 2 }\n");
    write_file(&ws, "src/extra.rs", b"pub fn extra() -> u32 { 99 }\n");
    let ckpt2 = capture_step(&store, &ledger, &ws, Some((&snap1, &tree1)), "v2", vec![]);
    let snap2 = Digest::parse(&ckpt2.snapshot_digest).expect("snap2");
    let tree2 = Digest::parse(&ckpt2.tree_digest).expect("tree2");
    let extra_digest = Digest::parse(&ckpt2.manifest.untracked_included[0].digest).expect("extra");
    corrupt_blob_on_disk(&store, &extra_digest);

    let ver2 = verify_checkpoint_migration_ready(
        store.cas(),
        &snap2,
        Some(&tree2),
        Some(&Digest::parse(&ckpt2.context_bundle_digest).expect("ctx2")),
        None,
    );
    assert!(!ver2.is_migration_allowed());
    assert!(matches!(
        &ver2.integrity,
        CheckpointIntegrity::Partial {
            verified_files: 1,
            corrupted_digests,
            affected_paths,
            recoverable_scope,
            ..
        } if corrupted_digests == &vec![extra_digest.to_string()]
            && affected_paths == &vec!["src/extra.rs".to_string()]
            && recoverable_scope.contains("prevent full recovery")
    ));

    let candidates = vec![
        to_candidate(&ckpt2, 2, 20_000),
        to_candidate(&ckpt1, 1, 10_000),
    ];
    assert!(matches!(
        select_valid_checkpoint(store.cas(), &candidates),
        CheckpointSelection::FallbackToPreviousValid { chosen, skipped_damaged, .. }
            if chosen.snapshot_digest == ckpt1.snapshot_digest && skipped_damaged.len() == 1
    ));

    let drill_dir = tmp.path().join("drill-isolated");
    let drill = run_checkpoint_restore_drill(&store, &candidates, &drill_dir).expect("drill");
    assert!(drill.fallback_used && drill.materialized.is_clean());
    assert_eq!(drill.selected_snapshot_digest, ckpt1.snapshot_digest);
    assert_eq!(
        fs::read_to_string(drill_dir.join("src/app.rs")).expect("read drill"),
        "pub fn v() -> u32 { 1 }\n"
    );

    let fork =
        fork_branch_from_checkpoint(&store, &ledger, "spawn", "fork/t2-recover", &candidates)
            .expect("fork");
    assert!(fork.fallback_used && fork.snapshot_digest == ckpt1.snapshot_digest);
    assert!(
        fork_branch_from_checkpoint(&store, &ledger, "spawn", "agent/t1", &candidates).is_err()
    );

    let rb = rollback_branch_non_destructive(
        &store,
        &ledger,
        "spawn",
        "agent/t1",
        &candidates,
        &actor(),
        30_000,
    )
    .expect("rollback");
    assert!(rb.fallback_used && rb.preserved_head_snapshot == ckpt2.snapshot_digest);

    let head = ledger
        .list_refs(Some("spawn"))
        .expect("refs")
        .into_iter()
        .find(|r| r.name == "agent/t1")
        .expect("agent/t1");
    let head_row = ledger
        .get_snapshot(&head.snapshot)
        .expect("snap")
        .expect("row");
    assert_eq!(head_row.tree, tree1);
    assert_eq!(head_row.parents, vec![snap2]);
    assert_ne!(head_row.tree, empty_tree_digest());
}
