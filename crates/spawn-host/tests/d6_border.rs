//! Black-box contract matrix for D6 Git border, Layer 0 materialization,
//! reflink/copy primitives, tracked-set scanning, and GC fence binding.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use spawn_cas::{Tree, TreeEntry, bind_gc_fence, verify_gc_fence};
use spawn_host::{
    BorderRefTarget, CasMerkleStore, D6RefKind, ExistingDestPolicy, GitBorderAdapter,
    InMemoryRefLedger, Layer0Options, PublishRequest, RefLedger, Scratch, TrackedSetPolicy,
    clone_or_copy, format_commit_body, materialize_layer0, reflink_supported, test_git_command,
};

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = test_git_command()
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn git_border_bidirectional_export_import_and_fsck_contract() {
    let s = Scratch::new("border");
    let store = CasMerkleStore::open(s.join("cas")).unwrap();
    let ledger = InMemoryRefLedger::new();

    let (b_txt, s_txt) = store.put_bytes_blob(b"hello world\n").unwrap();
    let (b_sh, s_sh) = store.put_bytes_blob(b"#!/bin/sh\necho hi\n").unwrap();
    let (b_sym, s_sym) = store.put_bytes_blob(b"README.md").unwrap();
    let tree = store
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file("README.md", &b_txt, s_txt),
                TreeEntry::executable("run.sh", &b_sh, s_sh),
                TreeEntry::symlink("link", &b_sym, s_sym),
            ])
            .unwrap(),
        )
        .unwrap();
    let body = format_commit_body(
        "Bot <bot@local> 1700000000 +0000",
        "Bot <bot@local> 1700000000 +0000",
        "init\n",
    );
    let pub1 = store
        .publish_snapshot(
            &ledger,
            &PublishRequest {
                project: "demo",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: None,
                tree: &tree,
                parents: &[],
                commit_body: &body,
                created_at_ms: 1_700_000_000_000,
                reason: "init",
                landing_task_id: None,
            },
        )
        .unwrap();

    let bare = s.join("export.git");
    fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "--quiet"]);
    let adapter = GitBorderAdapter::new();
    let exp = adapter
        .export_refs(
            &store,
            Some(&ledger),
            &bare,
            &[BorderRefTarget {
                git_ref: "refs/heads/main".into(),
                snapshot: pub1.snapshot.clone(),
            }],
        )
        .unwrap();
    assert_eq!(exp.refs.len(), 1);
    run_git(&bare, &["fsck", "--full", "--strict"]);
    assert_eq!(
        run_git(&bare, &["rev-parse", "refs/heads/main"]),
        pub1.git_oid.to_hex()
    );

    let store2 = CasMerkleStore::open(s.join("cas2")).unwrap();
    let ledger2 = InMemoryRefLedger::new();
    assert!(adapter.is_importable_bare_repo(&bare));
    let imp = adapter
        .import_bare_repo(&store2, &ledger2, "demo", &bare, "main")
        .unwrap();
    assert!(!imp.refs.is_empty());
    let refs = ledger2.list_refs(Some("demo")).unwrap();
    let main_r = refs.iter().find(|r| r.name == "main").unwrap();
    let snap2 = ledger2.get_snapshot(&main_r.snapshot).unwrap().unwrap();
    assert_eq!((snap2.tree, snap2.git_oid), (tree, pub1.git_oid));
}

#[test]
fn layer0_materialization_no_cas_hardlinks_tracked_policy_and_reflink() {
    let s = Scratch::new("l0-reflink");
    let store = CasMerkleStore::open(s.join("cas")).unwrap();

    let src = s.join("src");
    fs::create_dir_all(src.join("target")).unwrap();
    fs::create_dir_all(src.join(".claude")).unwrap();
    fs::write(src.join(".gitignore"), "ignored.log\n").unwrap();
    fs::write(src.join("ignored.log"), "no").unwrap();
    fs::write(src.join("target/out"), "no").unwrap();
    fs::write(src.join(".claude/settings.local.json"), "{}").unwrap();
    fs::write(src.join("keep.rs"), "pub fn ok() {}\n").unwrap();
    fs::set_permissions(src.join("keep.rs"), fs::Permissions::from_mode(0o644)).unwrap();

    let scanned = store
        .scan_workspace_tree(&src, &TrackedSetPolicy::default())
        .unwrap();
    let names: Vec<&[u8]> = scanned.iter().map(|e| e.path.as_bytes()).collect();
    assert!(names.contains(&b"keep.rs".as_slice()));
    assert!(!names.contains(&b"ignored.log".as_slice()));
    assert!(!names.contains(&b"target/out".as_slice()));
    assert!(!names.contains(&b".claude/settings.local.json".as_slice()));

    let (b_keep, s_keep) = store.put_bytes_blob(b"pub fn ok() {}\n").unwrap();
    let tree = store
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file("keep.rs", &b_keep, s_keep)]).unwrap(),
        )
        .unwrap();
    let dest = s.join("mat");
    materialize_layer0(
        &store,
        &tree,
        &dest,
        &Layer0Options {
            if_exists: ExistingDestPolicy::Replace,
            ..Layer0Options::default()
        },
    )
    .unwrap();
    let cas_ino = fs::metadata(store.cas().object_path(&b_keep))
        .unwrap()
        .ino();
    let dest_ino = fs::metadata(dest.join("keep.rs")).unwrap().ino();
    assert_ne!(cas_ino, dest_ino, "must never hard-link 0444 CAS object");

    let a = s.join("a.bin");
    let b = s.join("b.bin");
    fs::write(&a, vec![0x5Au8; 4096]).unwrap();
    let _ = reflink_supported(s.path());
    let _kind = clone_or_copy(&a, &b).unwrap();
    assert_eq!(fs::read(&b).unwrap(), fs::read(&a).unwrap());
    symlink(&a, s.join("sym")).unwrap();
    assert!(clone_or_copy(&s.join("sym"), &s.join("out")).is_err());

    let fence = spawn_cas::GcFenceBinding {
        db_system_id: "s".into(),
        db_oid: 1,
        schema_name: "public".into(),
    };
    bind_gc_fence(store.cas(), &fence).unwrap();
    verify_gc_fence(store.cas(), &fence, 0, 0).unwrap();
}
