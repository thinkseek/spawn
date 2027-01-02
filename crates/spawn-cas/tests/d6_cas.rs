//! Black-box contract matrix for D6 CAS: FastCDC v1 golden fixtures, Merkle
//! trees/mutations, Git OID projection, `CommitV2` / `CommitObject` dual V1/V2
//! encoding, `RefJournal` crash healing, GC fence, and 2-round persistent GC.

use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use spawn_cas::{
    CHUNK_MAX, COMMIT_V2_MAGIC, CasError, CommitActor, CommitIntent, CommitObject, CommitOrigin,
    CommitV2, DEFAULT_PERSISTENT_GC_GRACE, Digest, GcFenceBinding, GitOid, GitOidCache,
    JournalEntry, NS_ARTIFACTS, NS_BLOB, Snapshot, Store, Tree, TreeEntry, TreeEntryKind,
    TreeMutation, WorkBoundary, WorkChange, bind_gc_fence, empty_tree_digest, fastcdc_gear_table,
    git_blob_oid_of_bytes, next_chunk_len, project_blob_oid, project_snapshot_oid,
    project_tree_oid, sha256_of, verify_gc_fence,
};

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "scas-d6-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("mkdir");
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn splitmix64_bytes(len: usize, mut state: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        out.extend_from_slice(&z.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn v1_snap(tree: Digest, msg: &str) -> Snapshot {
    Snapshot {
        tree,
        parents: vec![],
        commit_body: format!("author a <a@b> 0 +0000\ncommitter a <a@b> 0 +0000\n\n{msg}\n")
            .into_bytes(),
    }
}

#[test]
fn snapshot_decode_rejects_duplicate_and_excess_parents() {
    let tree = empty_tree_digest();
    let parent = sha256_of(b"parent-1");
    let body = b"ok\n";
    let snapshot_bytes = |parents: &[Digest]| {
        use std::fmt::Write as _;
        let mut header = format!("spawn-snapshot-v1\ntree {tree}\n");
        for parent in parents {
            let _ = writeln!(header, "parent {parent}");
        }
        let _ = writeln!(header, "commit {}", body.len());
        let mut bytes = header.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    };

    let dup = snapshot_bytes(&[parent.clone(), parent.clone()]);
    assert!(matches!(
        Snapshot::decode(&dup),
        Err(CasError::BadFormat(_))
    ));
    let dup_snapshot = Snapshot {
        tree: tree.clone(),
        parents: vec![parent.clone(), parent],
        commit_body: body.to_vec(),
    };
    assert!(matches!(dup_snapshot.encode(), Err(CasError::BadFormat(_))));

    let over: Vec<Digest> = (0..=1024u32).map(|i| sha256_of(&i.to_be_bytes())).collect();
    assert!(matches!(
        Snapshot::decode(&snapshot_bytes(&over)),
        Err(CasError::BadFormat(_))
    ));

    let max: Vec<Digest> = (0..1024u32).map(|i| sha256_of(&i.to_be_bytes())).collect();
    assert!(Snapshot::decode(&snapshot_bytes(&max)).is_ok());
}

#[test]
fn d6_v1_golden_fastcdc_merkle_mutations_and_git_oid_projection() {
    let s = Scratch::new("v1");
    let store = Store::open(s.0.join("cas")).unwrap();
    let v1_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/d6-cas-v1");
    let m: serde_json::Value =
        serde_json::from_slice(&fs::read(v1_dir.join("manifest.json")).unwrap()).unwrap();

    let gear = fastcdc_gear_table();
    assert_eq!(
        format!("{:016x}", gear[0]),
        m["fastcdc_gear_0_hex"].as_str().unwrap()
    );
    assert_eq!(
        format!("{:016x}", gear[255]),
        m["fastcdc_gear_255_hex"].as_str().unwrap()
    );
    let seed = u64::from_str_radix(
        m["prng_seed_hex"]
            .as_str()
            .unwrap()
            .strip_prefix("0x")
            .unwrap(),
        16,
    )
    .unwrap();
    let payload = splitmix64_bytes(
        usize::try_from(m["prng_payload_len"].as_u64().unwrap()).unwrap(),
        seed,
    );
    let stored = store.put_blob(NS_BLOB, &mut payload.as_slice()).unwrap();
    assert!(stored.chunked && stored.digest == sha256_of(&payload));
    let cidx = store.read_chunk_index(&stored.digest).unwrap();
    assert_eq!(
        usize::try_from(cidx.chunks[0].len).unwrap(),
        next_chunk_len(&payload[..CHUNK_MAX])
    );
    assert_eq!(
        cidx.encode().unwrap(),
        fs::read(v1_dir.join("chunks.bin")).unwrap()
    );
    let mut reconstructed = Vec::new();
    store
        .stream_blob(&stored.digest, &mut reconstructed)
        .unwrap();
    assert_eq!(reconstructed, payload);

    let z = store.put_blob(NS_BLOB, &mut &b"z content\n"[..]).unwrap();
    let child = Tree::from_entries(vec![TreeEntry::file("z.txt", &z.digest, 10)]).unwrap();
    assert_eq!(
        child.encode().unwrap(),
        fs::read(v1_dir.join("child_tree.bin")).unwrap()
    );
    let empty = store.put_empty_tree().unwrap();
    assert_eq!(empty, empty_tree_digest());
    let b1 = store.put_blob(NS_BLOB, &mut &b"v1"[..]).unwrap();
    let path = vec![b"dir".to_vec(), b"a.txt".to_vec()];
    let t1 = store
        .apply_tree_mutations(
            &empty,
            &[TreeMutation::Upsert {
                path: path.clone(),
                kind: TreeEntryKind::File,
                id: b1.digest.as_bytes(),
                size: 2,
            }],
        )
        .unwrap();
    assert_eq!(
        store
            .apply_tree_mutations(&t1, &[TreeMutation::Remove { path }])
            .unwrap(),
        empty
    );

    let mut cache = GitOidCache::new();
    let snap = v1_snap(t1.clone(), "init");
    let _snap_d = store.put_merkle_snapshot(&snap).unwrap();
    assert_eq!(
        project_blob_oid(&store, &b1.digest, 2).unwrap(),
        git_blob_oid_of_bytes(b"v1")
    );
    assert_ne!(
        project_tree_oid(&store, &t1, &mut cache).unwrap(),
        project_snapshot_oid(&store, &snap, &[], &mut cache).unwrap()
    );
    assert!(store.sync_store().is_ok());
}

#[test]
fn blob_oid_cache_validates_size_for_reused_digest() {
    let s = Scratch::new("oid-size");
    let store = Store::open(s.0.join("cas")).unwrap();
    let stored = store.put_blob(NS_BLOB, &mut Cursor::new(b"v1")).unwrap();
    let tree = Tree::from_entries(vec![
        TreeEntry::file("a.txt", &stored.digest, 2),
        TreeEntry::file("b.txt", &stored.digest, 3),
    ])
    .unwrap();
    let digest = store.put_tree(&tree).unwrap();
    let mut cache = GitOidCache::new();
    assert!(matches!(
        project_tree_oid(&store, &digest, &mut cache),
        Err(CasError::CorruptIndex { .. })
    ));
}

#[test]
fn d6_v2_commit_golden_dual_decode_and_fail_closed_validation() {
    let s = Scratch::new("v2");
    let store = Store::open(s.0.join("cas")).unwrap();
    let v2_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/d6-cas-v2");
    let m: serde_json::Value =
        serde_json::from_slice(&fs::read(v2_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m["v"], 2);
    assert_eq!(
        empty_tree_digest().to_string(),
        m["empty_tree_sha256"].as_str().unwrap()
    );

    for (file, sha_key) in [
        ("commit_native.bin", "commit_native_sha256"),
        ("commit_minimal.bin", "commit_minimal_sha256"),
        ("commit_git_compat.bin", "commit_git_compat_sha256"),
    ] {
        let raw = fs::read(v2_dir.join(file)).unwrap();
        assert!(raw.starts_with(COMMIT_V2_MAGIC));
        assert_eq!(sha256_of(&raw).to_string(), m[sha_key].as_str().unwrap());
        let obj = CommitObject::decode(&raw).unwrap();
        let v2 = obj.as_v2().unwrap();
        assert_eq!(
            (v2.encode().unwrap(), v2.digest().unwrap()),
            (raw.clone(), sha256_of(&raw))
        );
    }

    let blob = store.put_blob(NS_BLOB, &mut Cursor::new(b"hi")).unwrap();
    let tree = store
        .put_tree(&Tree::from_entries(vec![TreeEntry::file("a.txt", &blob.digest, 2)]).unwrap())
        .unwrap();
    let v1_d = store
        .put_merkle_snapshot(&v1_snap(tree.clone(), "v1"))
        .unwrap();
    let v2 = CommitV2 {
        tree,
        parents: vec![v1_d.clone()],
        at_ms: 200,
        actor: CommitActor::Agent {
            id: "a1".into(),
            execution_id: Some("e1".into()),
            model_label: Some("m1".into()),
            preset_id: None,
        },
        intent: CommitIntent {
            origin: CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Checkpoint,
            },
            task_id: Some(7),
            transcript_ref: Some("transcript://e1/1".into()),
            message: "v2".into(),
        },
        git_compat_body: None,
    };
    let v2_d = store.put_commit_v2(&v2).unwrap();
    assert!(matches!(
        store.get_commit_object(&v1_d).unwrap(),
        CommitObject::V1(_)
    ));
    let loaded = store.get_commit_object(&v2_d).unwrap();
    assert_eq!((loaded.as_v2(), loaded.parents()), (Some(&v2), &[v1_d][..]));

    let mut bad = v2;
    bad.actor = CommitActor::Agent {
        id: String::new(),
        execution_id: None,
        model_label: None,
        preset_id: None,
    };
    assert!(bad.encode().is_err() && CommitV2::decode(b"bad-magic").is_err());

    let p = store.object_path(&v2_d);
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&p, b"tampered").unwrap();
    assert!(store.get_commit_object(&v2_d).is_err());
}

fn put_kept_graph(store: &Store) -> (Digest, Digest) {
    let kept_b = store.put_blob(NS_BLOB, &mut Cursor::new(b"keep")).unwrap();
    let kept_t = store
        .put_tree(&Tree::from_entries(vec![TreeEntry::file("k", &kept_b.digest, 4)]).unwrap())
        .unwrap();
    let kept_v1 = store
        .put_merkle_snapshot(&v1_snap(kept_t.clone(), "v1"))
        .unwrap();
    let kept_v2 = store
        .put_commit_v2(&CommitV2 {
            tree: kept_t,
            parents: vec![kept_v1],
            at_ms: 2,
            actor: CommitActor::Human { id: "u".into() },
            intent: CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Edit,
                    boundary: WorkBoundary::Checkpoint,
                },
                task_id: None,
                transcript_ref: None,
                message: "m".into(),
            },
            git_compat_body: None,
        })
        .unwrap();
    (kept_b.digest, kept_v2)
}

fn gc_store(s: &Scratch) -> (Store, Arc<Mutex<SystemTime>>, GcFenceBinding) {
    let now = Arc::new(Mutex::new(
        SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000),
    ));
    let clk = {
        let now = Arc::clone(&now);
        Arc::new(move || *now.lock().unwrap())
    };
    let store = Store::open(s.0.join("cas")).unwrap().with_clock(clk);
    let live = GcFenceBinding {
        db_system_id: "sys-1".into(),
        db_oid: 16384,
        schema_name: "public".into(),
    };
    (store, now, live)
}

#[test]
fn gc_persistent_protects_chunks_of_pinned_chunked_blob() {
    let s = Scratch::new("pinned-blob");
    let (store, now, live) = gc_store(&s);
    let payload = splitmix64_bytes(CHUNK_MAX + 1, 42);
    let blob = store.put_blob(NS_BLOB, &mut payload.as_slice()).unwrap();
    assert!(blob.chunked);
    store
        .pin("test", "pinned-blob", std::slice::from_ref(&blob.digest))
        .unwrap();
    bind_gc_fence(&store, &live).unwrap();

    store.gc_persistent(&[], &live, 0, Duration::ZERO).unwrap();
    *now.lock().unwrap() += Duration::from_secs(10);
    store.gc_persistent(&[], &live, 0, Duration::ZERO).unwrap();
    assert_eq!(store.read_blob(&blob.digest).unwrap(), payload);
}

#[test]
fn d6_ref_journal_healing_gc_fence_and_two_round_persistent_gc() {
    let s = Scratch::new("jgc");
    let (store, now, live) = gc_store(&s);

    let e1 = JournalEntry {
        seq: 1,
        project: "p".into(),
        name: "main".into(),
        kind: "main".into(),
        old_snapshot: None,
        new_snapshot: Digest::from_raw_sha256([0x11; 32]),
        git_oid: GitOid::parse_hex(&"a".repeat(40)).unwrap(),
        at_ms: 1000,
    };
    store.append_ref_journal(&e1).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(store.refs_journal_path())
        .unwrap()
        .write_all(b"{\"seq\":2,\"torn")
        .unwrap();
    let e2 = JournalEntry {
        seq: 2,
        old_snapshot: Some(e1.new_snapshot.clone()),
        new_snapshot: Digest::from_raw_sha256([0x22; 32]),
        at_ms: 2000,
        ..e1
    };
    store.append_ref_journal(&e2).unwrap();
    assert_eq!(
        (
            store.reconcile_entries_after(1).unwrap().len(),
            store.reconcile_entries_after(2).unwrap().len()
        ),
        (1, 0)
    );

    assert!(verify_gc_fence(&store, &live, 2, 2).is_err());
    bind_gc_fence(&store, &live).unwrap();
    verify_gc_fence(&store, &live, 2, 2).unwrap();
    assert!(
        verify_gc_fence(
            &store,
            &GcFenceBinding {
                db_oid: 99999,
                ..live.clone()
            },
            2,
            2
        )
        .is_err()
    );
    assert!(
        store
            .gc_persistent(&[], &live, 1, DEFAULT_PERSISTENT_GC_GRACE)
            .is_err()
    );

    let (kept_b, kept_v2) = put_kept_graph(&store);
    let orphan = store
        .put_blob(NS_BLOB, &mut Cursor::new(b"orphan"))
        .unwrap();
    assert!(
        store
            .gc_persistent(std::slice::from_ref(&kept_v2), &live, 2, Duration::ZERO)
            .unwrap()
            .deleted_objects
            .is_empty()
    );
    *now.lock().unwrap() += Duration::from_secs(10);
    assert!(
        !store
            .gc_persistent(&[kept_v2], &live, 2, Duration::ZERO)
            .unwrap()
            .deleted_objects
            .is_empty()
    );
    assert!(store.read(&kept_b).is_ok() && store.read(&orphan.digest).is_err());
}

#[test]
fn cairn_cas_gc_fence_proof_and_protocol_invariants_hold() {
    use spawn_cas::cas_gc_fence_verified::{
        SpawnCasGcFenceGcAction as GcAction, SpawnCasGcFenceLifecycle as Lifecycle,
        SpawnCasGcFenceObjectProtection as ObjectProtection,
        SpawnCasGcFenceSafetyViolation as SafetyViolation,
        SpawnCasGcFenceStepDisposition as StepDisposition,
        SpawnCasGcFenceTrackingState as TrackingState,
        SpawnCasGcFenceUnreachStepInput as UnreachStepInput, spawn_cas_gc_fence_decide_gc_action,
        spawn_cas_gc_fence_proto_init, spawn_cas_gc_fence_proto_sweep,
        spawn_cas_gc_fence_proto_tick_clock, spawn_cas_gc_fence_proto_touch_object,
        spawn_cas_gc_fence_proto_update_protection, spawn_cas_gc_fence_step_unreach,
    };

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let proof: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(root.join("spec/cairn/cas_gc_fence.proof.json")).expect("proof"),
    )
    .expect("valid proof json");

    let ca_hash = sha256_of(&fs::read(root.join("spec/cairn/cas_gc_fence.ca")).expect("read .ca"));
    let ca_hex = ca_hash.to_string();
    let ca_hex = ca_hex.strip_prefix("sha256:").expect("sha256 prefix");
    let sources = proof["sources"].as_array().expect("sources array");
    assert!(
        sources.iter().any(|s| s["sha256"].as_str() == Some(ca_hex)),
        "spec/cairn/cas_gc_fence.ca drifted from cas_gc_fence.proof.json"
    );

    let rs_hash = sha256_of(
        &fs::read(root.join("crates/spawn-cas/src/cas_gc_fence_verified.rs")).expect("read .rs"),
    );
    let rs_hex = rs_hash.to_string();
    let rs_hex = rs_hex.strip_prefix("sha256:").expect("sha256 prefix");
    assert_eq!(
        proof["rust_sha256"].as_str(),
        Some(rs_hex),
        "cas_gc_fence_verified.rs drifted from cas_gc_fence.proof.json"
    );

    let protocols = proof["protocols"].as_array().expect("protocols array");
    assert_eq!(protocols.len(), 1);
    assert_eq!(protocols[0]["name"].as_str(), Some("CasGcFenceProtocol"));
    assert_eq!(protocols[0]["bound"].as_u64(), Some(8));
    assert_eq!(protocols[0]["inductive"].as_bool(), Some(true));

    // Sub-ms ns advancement tiebreak resets consecutive_rounds to 1 and defers deletion.
    let reset = spawn_cas_gc_fence_step_unreach(UnreachStepInput {
        tracking: TrackingState::Tracked,
        prev_first_ms: 1000,
        prev_rounds: 3,
        mtime_ms: 1000,
        mtime_ns_advanced: true,
        now_ms: 100_000,
        grace_ms: 1000,
    });
    assert_eq!(reset.disposition, StepDisposition::Reset);
    assert_eq!(reset.consecutive_rounds, 1);
    assert_eq!(
        spawn_cas_gc_fence_decide_gc_action(ObjectProtection::Unprotected, reset.disposition, true),
        GcAction::Defer
    );

    // Multi-step protocol trace: reachable -> unprotected -> sweep 1 -> touch (resets) -> sweep 2 -> tick grace -> sweep 3 (deletes).
    let grace_ms = 86_400_000i64;
    let s = spawn_cas_gc_fence_proto_init();
    let s = spawn_cas_gc_fence_proto_update_protection(s, ObjectProtection::Unprotected);
    let s = spawn_cas_gc_fence_proto_sweep(s, grace_ms, false, true);
    assert_eq!(
        (s.lifecycle, s.consecutive_rounds, s.violation),
        (Lifecycle::Live, 1, SafetyViolation::NoneCairn)
    );
    let s = spawn_cas_gc_fence_proto_touch_object(s, 10_000);
    let s = spawn_cas_gc_fence_proto_sweep(s, grace_ms, false, true);
    assert_eq!(
        (s.lifecycle, s.consecutive_rounds, s.violation),
        (Lifecycle::Live, 1, SafetyViolation::NoneCairn)
    );
    let s = spawn_cas_gc_fence_proto_tick_clock(s, grace_ms);
    let s = spawn_cas_gc_fence_proto_sweep(s, grace_ms, false, true);
    assert_eq!(
        (s.lifecycle, s.violation),
        (Lifecycle::Deleted, SafetyViolation::NoneCairn)
    );
}

#[test]
fn tree_mutation_paths_and_oid_projection_enforce_max_tree_depth() {
    let s = Scratch::new("depth");
    let store = Store::open(s.0.join("cas")).unwrap();
    let blob = store.put_blob(NS_BLOB, &mut &b"leaf"[..]).unwrap();
    let mut tree = store
        .put_tree(&Tree::from_entries(vec![TreeEntry::file("f", &blob.digest, blob.size)]).unwrap())
        .unwrap();
    for _ in 0..129 {
        tree = store
            .put_tree(&Tree::from_entries(vec![TreeEntry::dir("d", &tree)]).unwrap())
            .unwrap();
    }
    assert!(matches!(
        project_tree_oid(&store, &tree, &mut GitOidCache::new()),
        Err(CasError::BadFormat(_))
    ));
    let upsert = |depth: usize| TreeMutation::Upsert {
        path: vec![b"d".to_vec(); depth],
        kind: TreeEntryKind::File,
        id: blob.digest.as_bytes(),
        size: blob.size,
    };
    let err = store
        .apply_tree_mutations(&empty_tree_digest(), &[upsert(130)])
        .unwrap_err();
    assert!(matches!(err, CasError::BadFormat(_)), "{err:?}");
    let deepest = store
        .apply_tree_mutations(&empty_tree_digest(), &[upsert(129)])
        .expect("MAX_TREE_DEPTH dirs plus a leaf is the accepted boundary");
    project_tree_oid(&store, &deepest, &mut GitOidCache::new())
        .expect("MAX_TREE_DEPTH dirs plus a leaf projects within the depth bound");
}

#[test]
fn gc_persistent_protects_chunk_index_of_ephemeral_namespace_blob() {
    let s = Scratch::new("ephemeral-chunked");
    let (store, now, live) = gc_store(&s);
    let payload = splitmix64_bytes(CHUNK_MAX + 1, 99);
    let blob = store
        .put_blob(NS_ARTIFACTS, &mut payload.as_slice())
        .unwrap();
    assert!(blob.chunked);
    bind_gc_fence(&store, &live).unwrap();
    store.gc_persistent(&[], &live, 0, Duration::ZERO).unwrap();
    *now.lock().unwrap() += Duration::from_secs(10);
    let report = store.gc_persistent(&[], &live, 0, Duration::ZERO).unwrap();
    assert!(report.deleted_chunk_indices.is_empty(), "{report:?}");
    assert_eq!(store.read_blob(&blob.digest).unwrap(), payload);
}
