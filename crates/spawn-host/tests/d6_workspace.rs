//! D6 Phase 4 Step 5 live PostgreSQL + CAS end-to-end integration tests (`#113` & `#95`):
//! - Full `WorkspaceStore` contract on pure-Rust [`D6Workspace<PgRefLedger>`]: `ensure_branch`,
//!   `mount` / `mount_when`, warm Layer 0 cache reuse & incremental `nearest` hard-linking without
//!   linking `<cas>/objects`, `canonical`, `is_mounted`, executables/symlinks/nested `.gitignore`,
//!   oversized file notices, `checkpoint` / `commit`, `land_main_snapshot`, clean & conflicting
//!   `merge_base` (`diff3` + `.merge/*`), `hold` locking, `set_aside` / `set_aside_when`, `unmount`,
//!   and `discard`.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;
use spawn_cas::{
    CasError, CommitActor, CommitIntent, CommitObject, CommitOrigin, DEFAULT_PERSISTENT_GC_GRACE,
    Digest, ExtraGcRoots, GcFenceBinding, GitOid, JournalEntry, Snapshot, Tree, TreeEntry,
    TreeEntryKind, TreeMutation, WorkBoundary, WorkChange,
};
use spawn_core::id::{BranchName, CommitId, WorkspaceId};
use spawn_core::port::{
    BaseMerge, Branch, Commit, MERGE_WAITS, MOUNT_CANCELLED, SetAside, UNMOUNT_IN_USE,
    WorkspaceError, WorkspaceStore,
};
use spawn_host::d6_workspace::{
    HostMemorySample, L1Admission, L1FallbackReason, L1FlushReason, L1TmpfsPolicy,
};
use spawn_host::workspace::{D6StoreOptions, DynRefLedger};
use spawn_host::{
    CasMerkleStore, D6RefKind, D6StoreError, D6Workspace, LedgerRef, LedgerSnapshot,
    LocalWorkspaceStore, RefLedger, SET_ASIDE_WAITS, bind_store_gc_fence, check_gc_fence,
    format_commit_body, reconcile_refs_journal, run_persistent_gc_for_ledger, test_git_command,
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{NodeEnroll, PostgresStore, RefKind, RemoteJobKind, RemoteJobSpec};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "spawn-host-step5-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct PgRefLedger {
    pg: PostgresStore,
    _schema: Arc<TestSchema>,
}

impl PgRefLedger {
    fn connect_in_schema(schema: Arc<TestSchema>) -> Self {
        let pg = schema.store();
        Self {
            pg,
            _schema: schema,
        }
    }

    fn connect_isolated(case: &str) -> Self {
        Self::connect_in_schema(Arc::new(TestSchema::new(case)))
    }
}

fn to_pg_kind(kind: D6RefKind) -> RefKind {
    match kind {
        D6RefKind::Main => RefKind::Main,
        D6RefKind::Branch => RefKind::Branch,
        D6RefKind::Wip => RefKind::Wip,
        D6RefKind::Tag => RefKind::Tag,
    }
}

fn from_pg_kind(kind: RefKind) -> D6RefKind {
    match kind {
        RefKind::Main => D6RefKind::Main,
        RefKind::Branch => D6RefKind::Branch,
        RefKind::Wip => D6RefKind::Wip,
        RefKind::Tag => D6RefKind::Tag,
    }
}

fn pg_row_to_ledger(r: spawn_postgres::SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
    let parents = r
        .parents
        .iter()
        .map(|p| Digest::parse(p))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(LedgerSnapshot {
        id: Digest::parse(&r.id)?,
        git_oid: GitOid::parse_hex(&r.git_oid)?,
        tree: Digest::parse(&r.tree)?,
        parents,
        project: r.project,
        created_at_ms: r.created_at_ms,
    })
}

impl RefLedger for PgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let parent_strs: Vec<String> = parents.iter().map(Digest::to_string).collect();
        let out = self
            .pg
            .record_snapshot(
                &id.to_string(),
                &git_oid.to_hex(),
                &tree.to_string(),
                &parent_strs,
                project,
                created_at_ms,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        Ok(Digest::parse(&out)?)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let row = self
            .pg
            .get_snapshot(&id.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        row.map(pg_row_to_ledger).transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let row = self
            .pg
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        row.map(pg_row_to_ledger).transpose()
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<std::collections::HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let ids: Vec<String> = ids.iter().map(Digest::to_string).collect();
        self.pg
            .snapshots_by_ids(&ids)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|row| Ok((Digest::parse(&row.id)?, pg_row_to_ledger(row)?)))
            .collect()
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.pg
            .snapshot_reaches(&roots, &target.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn reachable_snapshots(
        &self,
        roots: &[Digest],
    ) -> Result<std::collections::HashSet<Digest>, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.pg
            .reachable_snapshots(&roots)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|id| Digest::parse(&id).map_err(|e| D6StoreError::Ledger(e.to_string())))
            .collect()
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<std::collections::HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.pg
            .reachable_snapshot_rows(&roots)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|row| Ok((Digest::parse(&row.id)?, pg_row_to_ledger(row)?)))
            .collect()
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp_str = expected.map(Digest::to_string);
        let new_str = new_snapshot.to_string();
        let seq = self
            .pg
            .cas_ref(
                project,
                name,
                to_pg_kind(kind),
                exp_str.as_deref(),
                &new_str,
                reason,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger("negative seq".to_string()))
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let exp_str = expected_base.map(Digest::to_string);
        let new_str = new_snapshot.to_string();
        let seq = self
            .pg
            .land_main_ref(project, name, exp_str.as_deref(), &new_str, task_id, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger("negative seq".to_string()))
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        let rows = self
            .pg
            .list_refs(project)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        rows.into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: from_pg_kind(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        let strings = self
            .pg
            .list_remote_checkpoint_gc_roots()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        strings
            .into_iter()
            .map(|text| Ok(Digest::parse(&text)?))
            .collect()
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        self.pg
            .list_remote_checkpoint_gc_roots_typed()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        let count = self
            .pg
            .retire_project_refs(project, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        usize::try_from(count)
            .map_err(|_| D6StoreError::Ledger(format!("negative retired ref count: {count}")))
    }
}

fn setup_accepted_task(
    store: &PostgresStore,
    source: &str,
    project: &str,
    base_oid: &GitOid,
    candidate_oid: &GitOid,
) -> i64 {
    let mission = store
        .mission_add("D6 step5 gate", &json!([source]), "human")
        .expect("mission_add");
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
        .expect("mission_configure");
    let task = store
        .task_assign(
            mission,
            "ephemeral",
            "w_d6_step5",
            "land D6 commit",
            "default",
        )
        .expect("task_assign");
    store.task_delivered(task, 1).expect("task_delivered");
    assert!(store.task_reported(task, "done").expect("task_reported"));
    store
        .integrator_record(&json!({
            "type": "task.gated",
            "id": task,
            "revision": 0,
            "verdict": "accepted",
            "base": base_oid.to_hex(),
            "candidate": candidate_oid.to_hex(),
            "project": project,
        }))
        .expect("integrator_record accepted");
    task
}

#[test]
#[expect(clippy::too_many_lines)]
fn d6_workspace_pg_full_lifecycle_layer0_hold_merge_set_aside_and_discard() {
    let scratch = Scratch::new("pg_d6_ws");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("d6_ws_lifecycle"));
    let clock_ms = Arc::new(AtomicI64::new(1_700_100_000_000));
    let c = clock_ms.clone();
    let d6_root = scratch.join("d6-work");

    let store = D6Workspace::new("proj-d6", &d6_root, cas.clone(), ledger.clone(), 1024)
        .with_clock_ms(Arc::new(move || c.fetch_add(1_000, Ordering::Relaxed)));
    assert_eq!(store.project(), "proj-d6");

    // 1. ensure_branch bootstraps main & handles agent / commit forks & validation
    let b1 = BranchName::new("agent_1").expect("b1");
    let created = store.ensure_branch(&b1, None).expect("ensure_branch b1");
    assert!(matches!(created, Branch::Created(_)));
    assert_eq!(
        store.ensure_branch(&b1, None).expect("idempotent"),
        Branch::Existing
    );

    let main0 = store.main_snapshot().expect("main0").expect("seeded");
    assert_eq!(
        store
            .branch_head(&b1)
            .expect("head")
            .as_ref()
            .map(CommitId::as_str),
        Some(main0.git_oid.to_hex().as_str())
    );

    // Invalid from inputs are refused cleanly
    let b_bad = BranchName::new("agent_bad").expect("bad");
    for bad in ["-rf", "agent_missing", &main0.git_oid.to_hex()[..12]] {
        assert!(store.ensure_branch(&b_bad, Some(bad)).is_err());
    }

    // 2. Land seed tree onto main in PG via accepted landing task
    let (readme_d, readme_len) = cas.put_bytes_blob(b"line1\nline2\nline3\n").expect("blob");
    let (gi_root_d, gi_root_len) = cas.put_bytes_blob(b".env\n").expect("gi");
    let (gi_sub_d, gi_sub_len) = cas.put_bytes_blob(b"*.local\n").expect("sub gi");
    let (sub_keep_d, sub_keep_len) = cas.put_bytes_blob(b"keep\n").expect("keep");
    let sub_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file(b".gitignore".to_vec(), &gi_sub_d, gi_sub_len),
                TreeEntry::file(b"keep.txt".to_vec(), &sub_keep_d, sub_keep_len),
            ])
            .expect("sub tree"),
        )
        .expect("put sub tree");
    let t_seed = cas
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file(b".gitignore".to_vec(), &gi_root_d, gi_root_len),
                TreeEntry::file(b"README.md".to_vec(), &readme_d, readme_len),
                TreeEntry::dir(b"sub".to_vec(), &sub_tree),
            ])
            .expect("seed tree"),
        )
        .expect("put seed tree");

    let seed_ms = clock_ms.fetch_add(1_000, Ordering::Relaxed);
    let seed_body = format_commit_body(
        &format!("spawn <s@l> {} +0000", seed_ms / 1000),
        &format!("spawn <s@l> {} +0000", seed_ms / 1000),
        "seed repo\n",
    );
    let snap_seed = cas
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree: t_seed.clone(),
            parents: vec![main0.id.clone()],
            commit_body: seed_body,
        })
        .expect("put seed snap");
    let parent_oids = cas
        .resolve_parent_oids(ledger.as_ref(), std::slice::from_ref(&main0.id))
        .expect("parent oids");
    let seed_git_oid = cas
        .project_snapshot_oid(
            &cas.cas().read_merkle_snapshot(&snap_seed).expect("read"),
            &parent_oids,
        )
        .expect("oid");
    cas.cas().sync_store().expect("sync");
    ledger
        .record_snapshot(
            &snap_seed,
            &seed_git_oid,
            &t_seed,
            std::slice::from_ref(&main0.id),
            "proj-d6",
            seed_ms,
        )
        .expect("record seed");
    let task1 = setup_accepted_task(
        &ledger.pg,
        "/tmp/proj-d6-seed.git",
        "proj-d6",
        &main0.git_oid,
        &seed_git_oid,
    );
    store
        .land_main_snapshot(Some(&main0.id), &snap_seed, Some(task1), "seed main")
        .expect("land main seed");

    // 3. mount_when cancellation & mount + warm Layer 0 isolation check
    let b2 = BranchName::new("agent_2").expect("b2");
    store.ensure_branch(&b2, None).expect("b2 created");
    let cancelled = store.mount_when(&b2, &|| Err("cancelled before install".to_string()));
    assert!(matches!(
        cancelled,
        Err(WorkspaceError::Refused { ref code, .. }) if code == MOUNT_CANCELLED
    ));
    assert!(!d6_root.join("agent_2").exists());

    let ws2 = store.mount(&b2).expect("mount b2");
    assert!(store.is_mounted(&ws2));
    assert_eq!(store.canonical(&ws2), ws2);
    let ws2_dir = PathBuf::from(ws2.path());

    // Warm Layer 0 materialized under <root>/.d6/layers/<tree_hex>, distinct inode from CAS object
    let warm_readme = store.layer_path(&t_seed).join("README.md");
    let cas_readme = cas.cas().object_path(&readme_d);
    assert_ne!(
        fs::symlink_metadata(&warm_readme).expect("warm").ino(),
        fs::symlink_metadata(&cas_readme).expect("cas").ino()
    );
    // Writable workspace file is isolated from warm Layer 0 (editing workspace doesn't alter warm layer)
    fs::write(ws2_dir.join("README.md"), "line1\nbranch line\nline3\n").expect("edit");
    assert_eq!(
        fs::read_to_string(&warm_readme).expect("warm untouched"),
        "line1\nline2\nline3\n"
    );

    // 4. Executable (0755), symlink, nested ignored files, runtime files, and oversized cap notices
    fs::write(ws2_dir.join("run.sh"), "#!/bin/sh\necho d6\n").expect("sh");
    fs::set_permissions(ws2_dir.join("run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
    std::os::unix::fs::symlink("README.md", ws2_dir.join("readme.link")).expect("symlink");
    fs::write(ws2_dir.join(".env"), "IGNORED=yes\n").expect("env");
    fs::write(ws2_dir.join("sub/ignored.local"), "IGNORED_LOCAL=1\n").expect("local");
    fs::create_dir_all(ws2_dir.join("target")).expect("target");
    fs::write(ws2_dir.join("target/artifact.o"), "bin").expect("target file");
    fs::create_dir_all(ws2_dir.join(".claude")).expect("claude");
    fs::write(ws2_dir.join(".claude/scheduled_tasks.lock"), "123\n").expect("runtime");
    fs::write(ws2_dir.join("big.bin"), vec![9_u8; 2048]).expect("oversized");

    let Commit::Created(c1) = store
        .checkpoint(&ws2, "work checkpoint")
        .expect("checkpoint")
    else {
        panic!("expected Created");
    };
    assert_eq!(store.commit(&ws2, "noop").expect("noop"), Commit::Unchanged);

    // Notices surfaced for oversized file & marked told once
    let notices = store.notices(&ws2);
    assert_eq!(notices.len(), 1);
    assert!(notices[0].starts_with("big.bin"));
    store.notices_told(&ws2, &notices);
    assert!(store.notices(&ws2).is_empty());

    // Inspect PG spawn_snapshots & spawn_refs directly
    let pg_ref = ledger
        .pg
        .list_refs(Some("proj-d6"))
        .expect("list refs")
        .into_iter()
        .find(|r| r.name == "agent_2")
        .expect("agent_2 ref");
    let pg_snap = ledger
        .pg
        .get_snapshot(&pg_ref.snapshot)
        .expect("get_snapshot")
        .expect("snap");
    assert_eq!(pg_snap.git_oid, c1.as_str());
    let flat_b2 = cas
        .flatten_tree(&Digest::parse(&pg_snap.tree).expect("tree"))
        .expect("flatten");
    assert!(!flat_b2.contains_key(b".env".as_slice()));
    assert!(!flat_b2.contains_key(b"sub/ignored.local".as_slice()));
    assert!(!flat_b2.contains_key(b"target/artifact.o".as_slice()));
    assert!(!flat_b2.contains_key(b".claude/scheduled_tasks.lock".as_slice()));
    assert!(!flat_b2.contains_key(b"big.bin".as_slice()));
    assert_eq!(
        flat_b2[b"run.sh".as_slice()].kind,
        TreeEntryKind::Executable
    );
    assert_eq!(
        flat_b2[b"readme.link".as_slice()].kind,
        TreeEntryKind::Symlink
    );

    // Fork agent_3 from agent_2's commit OID & verify incremental Layer 0 hardlink reuse from nearest
    let b3 = BranchName::new("agent_3").expect("b3");
    store
        .ensure_branch(&b3, Some(c1.as_str()))
        .expect("fork from commit");
    let ws3 = store.mount(&b3).expect("mount b3");
    let layer_report = store.last_layer0_report().expect("layer0 report");
    assert!(
        layer_report.hardlinked_from_nearest >= 1 || layer_report.reused_existing_dest,
        "expected warm layer incremental reuse: {layer_report:?}"
    );
    assert_eq!(
        fs::read_to_string(Path::new(ws3.path()).join("run.sh")).expect("sh"),
        "#!/bin/sh\necho d6\n"
    );
    assert_eq!(
        fs::symlink_metadata(Path::new(ws3.path()).join("run.sh"))
            .expect("mode")
            .permissions()
            .mode()
            & 0o111,
        0o111
    );

    // Test discard on ws3
    store.discard(&ws3).expect("discard ws3");
    assert!(!store.is_mounted(&ws3));

    // 5. Land main edit (conflict on README.md) and test merge_base_when + hold + diff3 conflict
    let (main_conf_d, main_conf_len) = cas
        .put_bytes_blob(b"line1\nmain line\nline3\n")
        .expect("main blob");
    let t_main2 = cas
        .apply_mutations(
            &t_seed,
            &[TreeMutation::Upsert {
                path: vec![b"README.md".to_vec()],
                kind: TreeEntryKind::File,
                id: main_conf_d.as_bytes(),
                size: main_conf_len,
            }],
        )
        .expect("mutate");
    let main2_ms = clock_ms.fetch_add(1_000, Ordering::Relaxed);
    let main2_body = format_commit_body(
        &format!("spawn <s@l> {} +0000", main2_ms / 1000),
        &format!("spawn <s@l> {} +0000", main2_ms / 1000),
        "main conflict commit\n",
    );
    let snap_main2 = cas
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree: t_main2.clone(),
            parents: vec![snap_seed.clone()],
            commit_body: main2_body,
        })
        .expect("put snap_main2");
    let main2_oid = cas
        .project_snapshot_oid(
            &cas.cas().read_merkle_snapshot(&snap_main2).expect("read"),
            &[seed_git_oid],
        )
        .expect("oid");
    cas.cas().sync_store().expect("sync");
    ledger
        .record_snapshot(
            &snap_main2,
            &main2_oid,
            &t_main2,
            std::slice::from_ref(&snap_seed),
            "proj-d6",
            main2_ms,
        )
        .expect("record main2");
    let task2 = setup_accepted_task(
        &ledger.pg,
        "/tmp/proj-d6-main2.git",
        "proj-d6",
        &seed_git_oid,
        &main2_oid,
    );
    store
        .land_main_snapshot(Some(&snap_seed), &snap_main2, Some(task2), "main2 conflict")
        .expect("land main2");

    // merge_base_when refused when ready returns Err -> MERGE_WAITS
    let waits = store.merge_base_when(&ws2, &|| Err("engine busy".to_string()));
    assert!(matches!(
        waits,
        Err(WorkspaceError::Refused { ref code, .. }) if code == MERGE_WAITS
    ));

    // Hold lock blocks cross-thread merge_base until dropped
    let held = store.hold(&ws2).expect("hold acquired");
    let store_ref = Arc::new(store);
    let ws2_clone = ws2.clone();
    let store_bg = Arc::clone(&store_ref);
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let res = store_bg.merge_base(&ws2_clone);
        let _ = tx.send(res);
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(80)).is_err(),
        "merge_base must wait while hold guard is active"
    );
    drop(held);
    let merge_res = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("merge_base finishes after hold drop")
        .expect("merge_base ok");
    handle.join().expect("join");

    assert!(matches!(
        merge_res,
        BaseMerge::Conflicted {
            ref files,
            marked: true
        } if files == &vec!["README.md".to_string()]
    ));
    assert!(store_ref.has_pending_merge("agent_2"));
    let conflict_text = fs::read_to_string(ws2_dir.join("README.md")).expect("read marked");
    assert!(conflict_text.contains("<<<<<<<") && conflict_text.contains(">>>>>>>"));

    // Resolve markers & checkpoint -> 2-parent merge commit in PG spawn_snapshots
    fs::write(ws2_dir.join("README.md"), "line1\nresolved line\nline3\n").expect("resolve");
    let Commit::Created(resolved_oid) = store_ref
        .checkpoint(&ws2, "resolved conflict")
        .expect("commit resolution")
    else {
        panic!("expected Created merge commit");
    };
    assert!(!store_ref.has_pending_merge("agent_2"));
    let resolved_row = ledger
        .get_snapshot_by_oid(&GitOid::parse_hex(resolved_oid.as_str()).expect("oid"))
        .expect("get")
        .expect("row");
    assert_eq!(resolved_row.parents.len(), 2);
    assert_eq!(resolved_row.parents[1], snap_main2);

    // 6. set_aside_when refusal & success + unmount_when refusal & unmount
    let sa_waits = store_ref.set_aside_when(&b2, None, "cancel", &|| Err("typing".to_string()));
    assert!(matches!(
        sa_waits,
        Err(WorkspaceError::Refused { ref code, .. }) if code == SET_ASIDE_WAITS
    ));
    let sa = store_ref
        .set_aside_when(&b2, Some(&seed_git_oid.to_hex()), "cancel task", &|| Ok(()))
        .expect("set_aside");
    assert!(matches!(sa, SetAside::Created { .. }));
    assert_eq!(
        store_ref
            .set_aside_when(&b2, Some(&seed_git_oid.to_hex()), "cancel task", &|| Ok(()))
            .expect("retry"),
        sa
    );

    let unmount_denied = store_ref.unmount_when(&ws2, &|| {
        Err(WorkspaceError::Refused {
            code: UNMOUNT_IN_USE.to_string(),
            message: "live pane".to_string(),
        })
    });
    assert!(matches!(
        unmount_denied,
        Err(WorkspaceError::Refused { ref code, .. }) if code == UNMOUNT_IN_USE
    ));
    assert!(store_ref.is_mounted(&ws2));

    store_ref.unmount(&ws2).expect("unmount");
    assert!(!store_ref.is_mounted(&ws2));
}

fn seed_l1_main_with_blob(
    store: &D6Workspace<PgRefLedger>,
    ledger: &PgRefLedger,
    cas: &CasMerkleStore,
    project: &str,
    source: &str,
    blob_size: usize,
) {
    let base_branch = BranchName::new("seed_bootstrap").expect("branch");
    store.ensure_branch(&base_branch, None).expect("bootstrap");
    let main0 = store.main_snapshot().expect("main0").expect("present");
    let (blob_d, blob_len) = cas
        .put_bytes_blob(&vec![b'k'; blob_size])
        .expect("put blob");
    let tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"base.bin".to_vec(),
                &blob_d,
                blob_len,
            )])
            .expect("tree"),
        )
        .expect("put tree");
    let ts_ms = 1_700_000_005_000_i64;
    let body = format_commit_body(
        "spawn <s@l> 1700000005 +0000",
        "spawn <s@l> 1700000005 +0000",
        "seed l1 main\n",
    );
    let snap = Snapshot {
        tree: tree.clone(),
        parents: vec![main0.id.clone()],
        commit_body: body,
    };
    let snap_id = cas.cas().put_merkle_snapshot(&snap).expect("put snap");
    let git_oid = cas
        .project_snapshot_oid(&snap, &[main0.git_oid])
        .expect("project");
    ledger
        .record_snapshot(&snap_id, &git_oid, &tree, &snap.parents, project, ts_ms)
        .expect("record snap");
    let task_id = setup_accepted_task(&ledger.pg, source, project, &main0.git_oid, &git_oid);
    store
        .land_main_snapshot(Some(&main0.id), &snap_id, Some(task_id), "seed l1 main")
        .expect("land main");
}

fn verify_l1_host_memory_reserve_fallbacks(
    cas: &Arc<CasMerkleStore>,
    ledger: &Arc<PgRefLedger>,
    disk_root: &Path,
    tmpfs_root: &Path,
) {
    let gib = 1024_u64 * 1024 * 1024;
    // 1a) 128 GiB host with only 50 GiB available (< 64 GiB absolute floor) -> fallback to disk
    let low_abs_store = D6Workspace::new(
        "proj-l1",
        disk_root,
        cas.clone(),
        ledger.clone(),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
    .with_l1_policy(L1TmpfsPolicy::new(tmpfs_root, 16))
    .with_l1_memory_probe(Arc::new(move |_| {
        Some(HostMemorySample {
            total_bytes: 128 * gib,
            available_bytes: 50 * gib,
            tmpfs_available_bytes: Some(gib),
        })
    }));
    let b_low_abs = BranchName::new("agent_low64").expect("branch");
    low_abs_store
        .ensure_branch(&b_low_abs, None)
        .expect("ensure");
    let ws_low_abs = low_abs_store.mount(&b_low_abs).expect("mount fallback");
    assert!(matches!(
        low_abs_store.l1_admission("agent_low64"),
        Some(L1Admission::FallbackDisk {
            reason: L1FallbackReason::HostMemoryBelowReserve { .. },
            ..
        })
    ));
    assert!(Path::new(ws_low_abs.path()).starts_with(low_abs_store.root()));
    low_abs_store.discard(&ws_low_abs).expect("discard");

    // 1b) 1 TiB host with 100 GiB available (> 64 GiB, but < 15% of 1 TiB = 153.6 GiB) -> fallback
    let low_pct_store = D6Workspace::new(
        "proj-l1",
        disk_root,
        cas.clone(),
        ledger.clone(),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
    .with_l1_policy(L1TmpfsPolicy::new(tmpfs_root, 16))
    .with_l1_memory_probe(Arc::new(move |_| {
        Some(HostMemorySample {
            total_bytes: 1024 * gib,
            available_bytes: 100 * gib,
            tmpfs_available_bytes: Some(gib),
        })
    }));
    let b_low_pct = BranchName::new("agent_low15pct").expect("branch");
    low_pct_store
        .ensure_branch(&b_low_pct, None)
        .expect("ensure");
    let ws_low_pct = low_pct_store.mount(&b_low_pct).expect("mount fallback");
    assert!(matches!(
        low_pct_store.l1_admission("agent_low15pct"),
        Some(L1Admission::FallbackDisk {
            reason: L1FallbackReason::HostMemoryBelowReserve { .. },
            ..
        })
    ));
    assert_eq!(low_pct_store.l1_total_reserved_bytes(), 0);
    low_pct_store.discard(&ws_low_pct).expect("discard");
}

fn verify_l1_interval_and_pressure_flush(
    store: &D6Workspace<PgRefLedger>,
    cas: &CasMerkleStore,
    ws1: &WorkspaceId,
    ws1_dir: &Path,
    clock_ms: &AtomicI64,
) {
    // Dirty 20 KiB (< 80%), advance 65s -> triggers 60s interval flush into PG while staying in L1
    fs::write(ws1_dir.join("dirty1.bin"), vec![b'd'; 20 * 1024]).expect("write dirty1");
    assert_eq!(store.l1_needs_flush(ws1).expect("under 80%"), None);
    clock_ms.fetch_add(65_000, Ordering::Relaxed);
    assert!(matches!(
        store.l1_needs_flush(ws1).expect("interval elapsed"),
        Some(L1FlushReason::IntervalElapsed { .. })
    ));
    let interval_out = store
        .flush_l1_if_needed(ws1, "l1 interval flush")
        .expect("flush interval")
        .expect("triggered");
    assert!(matches!(interval_out.commit, Commit::Created(_)));
    assert_eq!(interval_out.demoted_to_disk, None);
    assert_eq!(interval_out.reclaimed_bytes, 0);
    assert_eq!(
        store
            .l1_accounting("agent_l1_one")
            .expect("acc")
            .flush_count,
        1
    );

    // Write another 60 KiB -> >= 560 KiB (80% threshold) -> pressure flush + demote to disk + reclaim L1
    fs::write(ws1_dir.join("pressure.bin"), vec![b'p'; 60 * 1024]).expect("write pressure");
    assert!(matches!(
        store.l1_needs_flush(ws1).expect("pressure threshold"),
        Some(L1FlushReason::UsageThreshold {
            threshold_pct: 80,
            ..
        })
    ));
    let pressure_out = store
        .flush_l1_if_needed(ws1, "l1 pressure reclaim")
        .expect("flush pressure")
        .expect("triggered");
    assert!(matches!(pressure_out.commit, Commit::Created(_)));
    assert!(pressure_out.reclaimed_bytes >= 600 * 1024);
    let disk_ws = pressure_out.demoted_to_disk.expect("demoted to disk");
    assert!(!store.is_mounted(ws1));
    assert!(store.is_mounted(&disk_ws));
    assert_eq!(store.l1_total_reserved_bytes(), 0);
    assert!(Path::new(disk_ws.path()).join("dirty1.bin").is_file());
    assert!(Path::new(disk_ws.path()).join("pressure.bin").is_file());
    let pg_head = store
        .branch_snapshot("agent_l1_one")
        .expect("head")
        .expect("some");
    let pg_flat = cas.flatten_tree(&pg_head.tree).expect("flatten");
    assert!(pg_flat.contains_key(b"pressure.bin".as_slice()));

    store.discard(&disk_ws).expect("discard demoted");
    assert_eq!(store.l1_total_reserved_bytes(), 0);
}

#[test]
fn d6_workspace_pg_l1_tmpfs_admission_fallback_pressure_flush_and_reclaim() {
    let scratch = Scratch::new("pg_l1_tmpfs");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("l1_tmpfs"));
    let disk_root = scratch.join("disk-work");
    let tmpfs_root = scratch.join("tmpfs-l1");
    let gib = 1024_u64 * 1024 * 1024;

    let clock_ms = Arc::new(AtomicI64::new(1_700_000_010_000));
    let clk = clock_ms.clone();
    let policy = L1TmpfsPolicy::new(&tmpfs_root, 1).with_per_workspace_quota_bytes(700 * 1024);
    let store = D6Workspace::new(
        "proj-l1",
        &disk_root,
        cas.clone(),
        ledger.clone(),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
    .with_clock_ms(Arc::new(move || clk.fetch_add(1_000, Ordering::Relaxed)))
    .with_l1_policy(policy)
    .with_l1_memory_probe(Arc::new(move |_| {
        Some(HostMemorySample {
            total_bytes: 512 * gib,
            available_bytes: 400 * gib,
            tmpfs_available_bytes: Some(gib),
        })
    }));

    // Seed 520 KiB baseline file onto PG main (within 700 KiB quota, < 80% = 560 KiB)
    seed_l1_main_with_blob(
        &store,
        &ledger,
        &cas,
        "proj-l1",
        "/tmp/proj-l1-seed.git",
        520 * 1024,
    );

    verify_l1_host_memory_reserve_fallbacks(&cas, &ledger, &disk_root, &tmpfs_root);

    // Admit branch 1 onto L1 tmpfs
    let b1 = BranchName::new("agent_l1_one").expect("b1");
    store.ensure_branch(&b1, None).expect("ensure b1");
    let ws1 = store.mount(&b1).expect("mount b1 on L1");
    assert!(matches!(
        store.l1_admission("agent_l1_one"),
        Some(L1Admission::AdmittedTmpfs { .. })
    ));
    let ws1_dir = PathBuf::from(ws1.path());
    assert!(ws1_dir.starts_with(store.l1_policy().expect("policy").tmpfs_root.clone()));
    assert!(store.l1_total_reserved_bytes() >= 520 * 1024);
    assert_eq!(store.l1_needs_flush(&ws1).expect("probe"), None);

    // Branch 2 would push total past 1 MiB budget (520 + 520 > 1024 KiB) -> falls back to disk
    let b2 = BranchName::new("agent_l1_two").expect("b2");
    store.ensure_branch(&b2, None).expect("ensure b2");
    let ws2 = store.mount(&b2).expect("mount b2 fallback");
    assert!(matches!(
        store.l1_admission("agent_l1_two"),
        Some(L1Admission::FallbackDisk {
            reason: L1FallbackReason::BudgetExceeded { .. },
            ..
        })
    ));
    assert!(Path::new(ws2.path()).starts_with(store.root()));
    store.discard(&ws2).expect("discard b2");

    verify_l1_interval_and_pressure_flush(&store, &cas, &ws1, &ws1_dir, &clock_ms);

    // Subsequent mount after reclaim succeeds on L1 and discard frees quota cleanly
    let b3 = BranchName::new("agent_l1_three").expect("b3");
    store.ensure_branch(&b3, None).expect("ensure b3");
    let ws3 = store.mount(&b3).expect("mount b3 on L1");
    assert!(matches!(
        store.l1_admission("agent_l1_three"),
        Some(L1Admission::AdmittedTmpfs { .. })
    ));
    store.discard(&ws3).expect("discard b3");
    assert_eq!(store.l1_total_reserved_bytes(), 0);
}

fn advance_concurrent_main_steps(
    coord_store: &D6Workspace<PgRefLedger>,
    coord_ledger: &PgRefLedger,
    cas: &CasMerkleStore,
) {
    for step in 0..3_usize {
        let main_now = coord_store.main_snapshot().expect("main").expect("some");
        let (bd, blen) = cas
            .put_bytes_blob(format!("main-step-{step}\n").as_bytes())
            .expect("blob");
        let next_tree = cas
            .apply_mutations(
                &main_now.tree,
                &[TreeMutation::Upsert {
                    path: vec![
                        b"main_updates".to_vec(),
                        format!("m{step}.txt").into_bytes(),
                    ],
                    kind: TreeEntryKind::File,
                    id: bd.as_bytes(),
                    size: blen,
                }],
            )
            .expect("mutate");
        let ts_ms = 1_700_000_100_000_i64 + i64::try_from(step).unwrap() * 1_000;
        let body = format_commit_body(
            "spawn <s@l> 1700000100 +0000",
            "spawn <s@l> 1700000100 +0000",
            &format!("main advance {step}\n"),
        );
        let snap = Snapshot {
            tree: next_tree.clone(),
            parents: vec![main_now.id.clone()],
            commit_body: body,
        };
        let sid = cas.cas().put_merkle_snapshot(&snap).expect("snap");
        let goid = cas
            .project_snapshot_oid(&snap, &[main_now.git_oid])
            .expect("oid");
        coord_ledger
            .record_snapshot(&sid, &goid, &next_tree, &snap.parents, "proj-conc", ts_ms)
            .expect("record");
        let task_id = setup_accepted_task(
            &coord_ledger.pg,
            &format!("/tmp/proj-conc-{step}.git"),
            "proj-conc",
            &main_now.git_oid,
            &goid,
        );
        coord_store
            .land_main_snapshot(Some(&main_now.id), &sid, Some(task_id), "concurrent main")
            .expect("land main");
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn verify_concurrent_pg_branches(
    coord_store: &D6Workspace<PgRefLedger>,
    cas: &CasMerkleStore,
    disk_root: &Path,
    mounted_branches: &[BranchName],
    unmounted_branches: &[BranchName],
) {
    for b in mounted_branches {
        let dir = disk_root.join(b.as_str());
        let ws = spawn_core::id::WorkspaceId::new(format!("{b}:{}", dir.display())).expect("id");
        assert!(!matches!(
            coord_store.merge_base(&ws).expect("final merge_base"),
            BaseMerge::Conflicted { .. }
        ));
    }
    for b in unmounted_branches {
        assert!(!matches!(
            coord_store
                .merge_main_clean(b)
                .expect("final merge_main_clean"),
            BaseMerge::Conflicted { .. }
        ));
        assert!(!disk_root.join(b.as_str()).exists());
    }
    for (idx, b) in mounted_branches.iter().enumerate() {
        let head = coord_store
            .branch_snapshot(b.as_str())
            .expect("get")
            .expect("head");
        let flat = cas.flatten_tree(&head.tree).expect("flatten");
        for step in 0..3_usize {
            assert!(flat.contains_key(format!("main_updates/m{step}.txt").as_bytes()));
        }
        for round in 0..4_usize {
            assert!(flat.contains_key(format!("workers/w{idx}/r{round}.txt").as_bytes()));
        }
    }
    for b in unmounted_branches {
        let head = coord_store
            .branch_snapshot(b.as_str())
            .expect("get")
            .expect("head");
        let flat = cas.flatten_tree(&head.tree).expect("flatten");
        for step in 0..3_usize {
            assert!(flat.contains_key(format!("main_updates/m{step}.txt").as_bytes()));
        }
    }
    let journal = cas.cas().read_ref_journal().expect("read refs.journal");
    assert!(
        journal.len() >= 20,
        "expected >= 20 ref journal transitions, got {}",
        journal.len()
    );
}

#[test]
fn d6_workspace_pg_concurrent_8_branches_checkpoint_and_merge_main_clean() {
    use std::sync::Barrier;

    let scratch = Scratch::new("pg_concurrent_8");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("cas"));
    let disk_root = scratch.join("work");
    let schema = Arc::new(TestSchema::new("concurrent8"));
    let cap = spawn_host::DEFAULT_MAX_FILE_BYTES;
    let open_conc = || {
        let l = Arc::new(PgRefLedger::connect_in_schema(Arc::clone(&schema)));
        let ws = D6Workspace::new("proj-conc", &disk_root, cas.clone(), l.clone(), cap);
        (l, ws)
    };
    let (coord_ledger, coord_store) = open_conc();

    seed_l1_main_with_blob(
        &coord_store,
        &coord_ledger,
        &cas,
        "proj-conc",
        "/tmp/proj-conc-init.git",
        1024,
    );

    let mounted_branches: Vec<BranchName> = (0..8)
        .map(|i| BranchName::new(format!("agent_c{i}")).expect("branch"))
        .collect();
    let unmounted_branches: Vec<BranchName> = (0..4)
        .map(|i| BranchName::new(format!("unmounted_c{i}")).expect("branch"))
        .collect();
    for b in mounted_branches.iter().chain(&unmounted_branches) {
        coord_store.ensure_branch(b, None).expect("ensure branch");
    }

    let worker_stores: Vec<_> = (0..8).map(|_| open_conc().1).collect();
    let merger_stores: Vec<_> = (0..4).map(|_| open_conc().1).collect();

    let barrier = Arc::new(Barrier::new(13));
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        let b_main = barrier.clone();
        let cs = &coord_store;
        let cl = &coord_ledger;
        let cas_ref = &cas;
        handles.push(scope.spawn(move || {
            b_main.wait();
            advance_concurrent_main_steps(cs, cl, cas_ref);
        }));

        for (idx, (store, branch)) in worker_stores.into_iter().zip(&mounted_branches).enumerate() {
            let b_w = barrier.clone();
            handles.push(scope.spawn(move || {
                b_w.wait();
                let ws = store.mount(branch).expect("mount");
                let dir = PathBuf::from(ws.path());
                fs::create_dir_all(dir.join(format!("workers/w{idx}"))).expect("mkdir");
                for round in 0..4_usize {
                    fs::write(
                        dir.join(format!("workers/w{idx}/r{round}.txt")),
                        format!("worker={idx} round={round}\n"),
                    )
                    .expect("write");
                    assert!(matches!(
                        store
                            .checkpoint(&ws, &format!("w{idx} r{round}"))
                            .expect("ckpt"),
                        Commit::Created(_)
                    ));
                    assert_eq!(
                        store.checkpoint(&ws, "noop").expect("noop"),
                        Commit::Unchanged
                    );
                    let m = store.merge_base(&ws).expect("merge_base");
                    assert!(!matches!(m, BaseMerge::Conflicted { .. }));
                }
            }));
        }

        for (store, branch) in merger_stores.into_iter().zip(&unmounted_branches) {
            let b_u = barrier.clone();
            handles.push(scope.spawn(move || {
                b_u.wait();
                for _ in 0..6 {
                    let res = store.merge_main_clean(branch).expect("merge_main_clean");
                    assert!(!matches!(res, BaseMerge::Conflicted { .. }));
                    std::thread::sleep(Duration::from_millis(8));
                }
            }));
        }
        for h in handles {
            h.join().expect("thread succeeded cleanly");
        }
    });

    verify_concurrent_pg_branches(
        &coord_store,
        &cas,
        &disk_root,
        &mounted_branches,
        &unmounted_branches,
    );
}

#[test]
fn d6_workspace_pg_same_second_identical_commits_are_idempotent() {
    let scratch = Scratch::new("pg_same_second_idempotent");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("same_sec_idempotent"));
    let disk_root = scratch.join("disk-work");

    let store_a = D6Workspace::new(
        "proj-sec",
        &disk_root,
        cas.clone(),
        ledger.clone(),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
    .with_clock_ms(Arc::new(|| 1_700_000_050_111));
    let store_b = D6Workspace::new(
        "proj-sec",
        &disk_root,
        cas,
        ledger,
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
    .with_clock_ms(Arc::new(|| 1_700_000_050_987));

    let b1 = BranchName::new("agent_sec_a").expect("b1");
    let b2 = BranchName::new("agent_sec_b").expect("b2");
    store_a.ensure_branch(&b1, None).expect("ensure b1");
    store_b.ensure_branch(&b2, None).expect("ensure b2");

    let ws1 = store_a.mount(&b1).expect("mount b1");
    let ws2 = store_b.mount(&b2).expect("mount b2");
    fs::write(Path::new(ws1.path()).join("same.txt"), b"identical\n").expect("write w1");
    fs::write(Path::new(ws2.path()).join("same.txt"), b"identical\n").expect("write w2");

    let c1 = store_a
        .checkpoint(&ws1, "identical commit")
        .expect("checkpoint w1");
    let c2 = store_b
        .checkpoint(&ws2, "identical commit")
        .expect("checkpoint w2 same second must not hit 23505");
    assert_eq!(c1, c2);
    assert!(matches!(c1, Commit::Created(_)));

    let s1 = store_a
        .branch_snapshot("agent_sec_a")
        .expect("s1")
        .expect("some s1");
    let s2 = store_b
        .branch_snapshot("agent_sec_b")
        .expect("s2")
        .expect("some s2");
    assert_eq!(s1.id, s2.id);
    assert_eq!(s1.created_at_ms, 1_700_000_050_000);
    assert_eq!(s2.created_at_ms, 1_700_000_050_000);
}

#[test]
fn local_workspace_store_d6_native_lifecycle_and_l1_tmpfs() {
    let scratch = Scratch::new("local_d6_native");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("cas"));
    let ledger_pg = Arc::new(PgRefLedger::connect_isolated("local_d6_native"));
    let ledger: DynRefLedger = ledger_pg.clone();
    let tmpfs_root = scratch.join("l1-tmpfs");

    let opts = D6StoreOptions::new(cas.clone(), ledger, spawn_host::DEFAULT_MAX_FILE_BYTES)
        .with_l1_policy(L1TmpfsPolicy::new(&tmpfs_root, 32));
    let store = LocalWorkspaceStore::d6("proj-local-d6", scratch.join("disk-work"), opts);
    assert_eq!(store.backend_name(), "d6");

    let branch = BranchName::new("agent_local_d6").expect("branch");
    store.ensure_branch(&branch, None).expect("ensure_branch");
    let ws = store.mount(&branch).expect("mount");
    assert!(store.is_mounted(&ws));
    assert!(Path::new(ws.path()).starts_with(spawn_host::canonical_root(&tmpfs_root)));
    assert!(store.d6_workspace().l1_policy().is_some());

    let dir = PathBuf::from(ws.path());
    fs::write(dir.join("main.rs"), "fn main() {}\n").expect("write");
    assert!(matches!(
        store.checkpoint(&ws, "first d6 commit").expect("ckpt"),
        Commit::Created(_)
    ));
    assert!(store.d6_l1_reserved_bytes() > 0);
    assert_eq!(
        store.checkpoint(&ws, "noop").expect("noop"),
        Commit::Unchanged
    );

    // Advance PG main independently and test merge_base through LocalWorkspaceStore
    let d6 = store.d6_workspace();
    let main_now = d6.main_snapshot().expect("main").expect("seeded");
    let (bd, blen) = cas.put_bytes_blob(b"upstream change\n").expect("blob");
    let next_tree = cas
        .apply_mutations(
            &main_now.tree,
            &[TreeMutation::Upsert {
                path: vec![b"UPSTREAM.md".to_vec()],
                kind: TreeEntryKind::File,
                id: bd.as_bytes(),
                size: blen,
            }],
        )
        .expect("tree");
    let snap = Snapshot {
        tree: next_tree.clone(),
        parents: vec![main_now.id.clone()],
        commit_body: format_commit_body(
            "spawn <t@localhost> 1700000100 +0000",
            "spawn <t@localhost> 1700000100 +0000",
            "upstream\n",
        ),
    };
    let snap_id = cas.cas().put_merkle_snapshot(&snap).expect("put snap");
    let oid = cas
        .project_snapshot_oid(&snap, &[main_now.git_oid])
        .expect("oid");
    ledger_pg
        .pg
        .record_snapshot(
            &snap_id.to_string(),
            &oid.to_hex(),
            &next_tree.to_string(),
            &[main_now.id.to_string()],
            "proj-local-d6",
            1_700_000_100_000,
        )
        .expect("record");
    let task_id = setup_accepted_task(
        &ledger_pg.pg,
        "/tmp/local-d6-main.git",
        "proj-local-d6",
        &main_now.git_oid,
        &oid,
    );
    let _ = d6
        .land_main_snapshot(Some(&main_now.id), &snap_id, Some(task_id), "land")
        .expect("land main");

    assert!(matches!(
        store.merge_base(&ws).expect("merge_base"),
        BaseMerge::Merged { .. }
    ));
    assert!(Path::new(ws.path()).join("UPSTREAM.md").is_file());
    assert!(matches!(
        store
            .set_aside_when(&branch, None, "pause d6", &|| Ok(()))
            .expect("set_aside"),
        SetAside::Created { .. }
    ));
    store.unmount(&ws).expect("unmount");
    assert!(!store.is_mounted(&ws));
    assert_eq!(store.d6_l1_reserved_bytes(), 0);
    let refs = ledger_pg
        .list_refs(Some("proj-local-d6"))
        .expect("list_refs");
    assert!(refs.iter().any(|r| r.name == "agent_local_d6"));
}

fn copy_cas_dir_excluding_fence_and_journal(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read src") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if name == ".gc-fence" || name == "refs.journal" || name == ".lock" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry.file_type().expect("file type");
        if ft.is_dir() {
            copy_cas_dir_excluding_fence_and_journal(&from, &to);
        } else if ft.is_file() {
            fs::copy(&from, &to).expect("copy cas entry");
            let mode = fs::metadata(&from).expect("meta").permissions().mode() & 0o777;
            fs::set_permissions(&to, fs::Permissions::from_mode(mode)).expect("chmod copy");
        }
    }
}

fn binding_from_pg(pg: &PostgresStore) -> GcFenceBinding {
    let ident = pg.database_identity().expect("database_identity");
    GcFenceBinding {
        db_system_id: ident.db_system_id,
        db_oid: ident.db_oid,
        schema_name: ident.schema_name,
    }
}

#[test]
#[expect(clippy::too_many_lines)]
fn d6_workspace_pg_host_and_pg_restart_recovery_with_gc_fence_and_journal() {
    let scratch = Scratch::new("host_pg_restart");
    let cas_dir = scratch.join("cas");
    let cas = Arc::new(CasMerkleStore::open(&cas_dir).expect("open cas"));
    let live_pg = Arc::new(PgRefLedger::connect_isolated("host_pg_restart_live"));
    let live_binding = binding_from_pg(&live_pg.pg);
    bind_store_gc_fence(&cas, &live_binding).expect("bind live gc fence");

    let live_dyn: DynRefLedger = live_pg.clone();
    let store = LocalWorkspaceStore::d6(
        "restart-proj",
        scratch.join("disk-work"),
        D6StoreOptions::new(cas.clone(), live_dyn, spawn_host::DEFAULT_MAX_FILE_BYTES),
    );
    let d6 = store.d6_workspace();

    // Seed initial main (seq=1) deterministically so backup restore drill can match seq=1.
    let (base_id, base_sz) = cas.put_bytes_blob(b"base v0\n").expect("base blob");
    let main0_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"README.md".to_vec(),
                &base_id,
                base_sz,
            )])
            .expect("main0 tree"),
        )
        .expect("store main0 tree");
    let main0_snap = Snapshot {
        tree: main0_tree.clone(),
        parents: Vec::new(),
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000100 +0000",
            "Spawn <spawn@localhost> 1700000100 +0000",
            "Bootstrap main\n",
        ),
    };
    let main0_digest = cas
        .cas()
        .put_merkle_snapshot(&main0_snap)
        .expect("put main0");
    let main0_git_oid = cas
        .project_snapshot_oid(&main0_snap, &[])
        .expect("main0 oid");
    cas.cas().sync_store().expect("sync main0");
    let seq1 = d6
        .land_main_snapshot(None, &main0_digest, None, "bootstrap main")
        .expect("bootstrap main");
    assert_eq!(seq1, 1);

    let branch = BranchName::new("agent_rec").expect("branch");
    store.ensure_branch(&branch, None).expect("ensure_branch");
    let ws = store.mount(&branch).expect("mount");
    let dir = PathBuf::from(ws.path());
    fs::write(dir.join("state.txt"), "v1\n").expect("write v1");
    assert!(matches!(
        store.checkpoint(&ws, "ckpt v1").expect("ckpt v1"),
        Commit::Created(_)
    ));
    fs::write(dir.join("state.txt"), "v2\n").expect("write v2");
    fs::write(dir.join("extra.txt"), "persisted\n").expect("write extra");
    assert!(matches!(
        store.checkpoint(&ws, "ckpt v2").expect("ckpt v2"),
        Commit::Created(_)
    ));

    // Advance main cleanly (with Spawn-Task trailer for journal replay verification).
    let (land_blob_id, land_blob_sz) = cas.put_bytes_blob(b"upstream restart\n").expect("land");
    let main1_tree = cas
        .apply_mutations(
            &main0_tree,
            &[TreeMutation::Upsert {
                path: vec![b"UPSTREAM.md".to_vec()],
                kind: TreeEntryKind::File,
                id: land_blob_id.as_bytes(),
                size: land_blob_sz,
            }],
        )
        .expect("main1 tree");
    let draft_body = format_commit_body(
        "Gate <gate@spawn.local> 1700000200 +0000",
        "Gate <gate@spawn.local> 1700000200 +0000",
        "Land upstream\n\nSpawn-Task: 1\n",
    );
    let main1_draft = Snapshot {
        tree: main1_tree.clone(),
        parents: vec![main0_digest.clone()],
        commit_body: draft_body,
    };
    let main1_git_oid = cas
        .project_snapshot_oid(&main1_draft, &[main0_git_oid])
        .expect("main1 oid");
    let live_task = setup_accepted_task(
        &live_pg.pg,
        "/tmp/restart-proj.git",
        "restart-proj",
        &main0_git_oid,
        &main1_git_oid,
    );
    assert_eq!(live_task, 1);
    let main1_snap = Snapshot {
        tree: main1_tree.clone(),
        parents: vec![main0_digest.clone()],
        commit_body: format_commit_body(
            "Gate <gate@spawn.local> 1700000200 +0000",
            "Gate <gate@spawn.local> 1700000200 +0000",
            &format!("Land upstream\n\nSpawn-Task: {live_task}\n"),
        ),
    };
    let main1_digest = cas
        .cas()
        .put_merkle_snapshot(&main1_snap)
        .expect("put main1");
    cas.cas().sync_store().expect("sync main1");
    d6.land_main_snapshot(
        Some(&main0_digest),
        &main1_digest,
        Some(live_task),
        "land upstream",
    )
    .expect("land upstream");
    store.unmount(&ws).expect("unmount");

    let live_seq = live_pg.pg.latest_ref_log_seq().expect("live seq");
    assert!(live_seq >= 5);

    // Host restart: drop handles, reopen CAS + store, verify GC Fence & mounted workspace contents.
    drop(store);
    drop(cas);
    let reopened_cas = Arc::new(CasMerkleStore::open(&cas_dir).expect("reopen cas"));
    let status =
        check_gc_fence(&reopened_cas, &live_binding, live_seq).expect("gc fence post-restart");
    assert_eq!(status.pg_latest_ref_seq, live_seq);
    assert_eq!(status.journal_latest_seq, live_seq);

    let reopened_store = LocalWorkspaceStore::d6(
        "restart-proj",
        scratch.join("disk-work"),
        D6StoreOptions::new(
            reopened_cas.clone(),
            live_pg.clone(),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ),
    );
    let ws2 = reopened_store.mount(&branch).expect("remount");
    assert_eq!(
        fs::read_to_string(Path::new(ws2.path()).join("state.txt")).expect("state v2"),
        "v2\n"
    );
    assert_eq!(
        fs::read_to_string(Path::new(ws2.path()).join("extra.txt")).expect("extra"),
        "persisted\n"
    );
    reopened_store.unmount(&ws2).expect("unmount reopened");

    // Drill schema must fail closed against live CAS .gc-fence on both check and GC.
    let drill_pg = Arc::new(PgRefLedger::connect_isolated("host_pg_restart_drill"));
    let drill_binding = binding_from_pg(&drill_pg.pg);
    assert!(matches!(
        check_gc_fence(&reopened_cas, &drill_binding, 0),
        Err(D6StoreError::Cas(CasError::GcFenceMismatch { .. }))
    ));
    assert!(matches!(
        run_persistent_gc_for_ledger(
            &reopened_cas,
            drill_pg.as_ref(),
            &drill_binding,
            0,
            DEFAULT_PERSISTENT_GC_GRACE,
        ),
        Err(D6StoreError::Cas(CasError::GcFenceMismatch { .. }))
    ));

    // Simulated PG crash/restore lag at seq=1 + torn partial tail line in refs.journal.
    let restored_cas_dir = scratch.join("cas-restored");
    copy_cas_dir_excluding_fence_and_journal(&cas_dir, &restored_cas_dir);
    let mut journal_bytes =
        fs::read(reopened_cas.cas().refs_journal_path()).expect("read refs.journal");
    journal_bytes.extend_from_slice(b"{\"seq\":999,\"torn\":");
    fs::write(restored_cas_dir.join("refs.journal"), &journal_bytes)
        .expect("write restored journal");
    let restored_cas =
        Arc::new(CasMerkleStore::open(&restored_cas_dir).expect("open restored cas"));

    let restored_pg = Arc::new(PgRefLedger::connect_isolated("host_pg_restart_backup"));
    let restored_binding = binding_from_pg(&restored_pg.pg);
    bind_store_gc_fence(&restored_cas, &restored_binding).expect("bind restored fence");

    let backup_task = setup_accepted_task(
        &restored_pg.pg,
        "/tmp/restart-proj.git",
        "restart-proj",
        &main0_git_oid,
        &main1_git_oid,
    );
    assert_eq!(backup_task, live_task);
    restored_pg
        .record_snapshot(
            &main0_digest,
            &main0_git_oid,
            &main0_tree,
            &[],
            "restart-proj",
            1_700_000_100_000,
        )
        .expect("record backup main0");
    assert_eq!(
        restored_pg
            .land_main_ref(
                "restart-proj",
                "main",
                None,
                &main0_digest,
                None,
                "backup init"
            )
            .expect("land backup main0"),
        1
    );

    assert!(matches!(
        check_gc_fence(&restored_cas, &restored_binding, 1),
        Err(D6StoreError::Cas(CasError::GcFenceBehindJournal {
            pg_latest_ref_seq: 1,
            ..
        }))
    ));

    let rep1 = reconcile_refs_journal(&restored_cas, restored_pg.as_ref(), 1, "host_pg_restart")
        .expect("reconcile suffix");
    assert!(rep1.entries_replayed >= 4, "{rep1:?}");
    assert_eq!(rep1.last_ledger_seq, live_seq);

    let rep2 = reconcile_refs_journal(
        &restored_cas,
        restored_pg.as_ref(),
        live_seq,
        "host_pg_restart",
    )
    .expect("idempotent second reconcile");
    assert_eq!(rep2.entries_considered, 0);
    assert_eq!(rep2.entries_replayed, 0);

    let new_seq = restored_pg.pg.latest_ref_log_seq().expect("restored seq");
    assert_eq!(new_seq, live_seq);
    check_gc_fence(&restored_cas, &restored_binding, new_seq)
        .expect("gc fence passes after reconcile");

    let restored_store = LocalWorkspaceStore::d6(
        "restart-proj",
        scratch.join("restored-disk-work"),
        D6StoreOptions::new(
            restored_cas,
            restored_pg,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ),
    );
    let ws3 = restored_store.mount(&branch).expect("mount restored");
    assert_eq!(
        fs::read_to_string(Path::new(ws3.path()).join("state.txt")).expect("restored state v2"),
        "v2\n"
    );
    assert_eq!(
        fs::read_to_string(Path::new(ws3.path()).join("extra.txt")).expect("restored extra"),
        "persisted\n"
    );
    restored_store.unmount(&ws3).expect("unmount restored");
}

struct PinTestFixture {
    scratch: Scratch,
    cas_dir: PathBuf,
    cas: Arc<CasMerkleStore>,
    ledger_pg: Arc<PgRefLedger>,
    store: LocalWorkspaceStore,
    main0_snap: Snapshot,
    main0_digest: Digest,
    branch: BranchName,
    project: String,
}

fn seed_bootstrap_main_and_agent(
    scratch_prefix: &str,
    schema_name: &str,
    project: &str,
    branch_name: &str,
) -> PinTestFixture {
    let scratch = Scratch::new(scratch_prefix);
    let cas_dir = scratch.join("cas");
    let cas = Arc::new(CasMerkleStore::open(&cas_dir).expect("open cas"));
    let ledger_pg = Arc::new(PgRefLedger::connect_isolated(schema_name));
    let binding = binding_from_pg(&ledger_pg.pg);
    bind_store_gc_fence(&cas, &binding).expect("bind gc fence");

    let dyn_ledger: DynRefLedger = ledger_pg.clone();
    let store = LocalWorkspaceStore::d6(
        project,
        scratch.join("work"),
        D6StoreOptions::new(cas.clone(), dyn_ledger, spawn_host::DEFAULT_MAX_FILE_BYTES),
    );
    let d6 = store.d6_workspace();

    let (base_id, base_sz) = cas.put_bytes_blob(b"base v0\n").expect("base blob");
    let main0_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"README.md".to_vec(),
                &base_id,
                base_sz,
            )])
            .expect("main0 tree"),
        )
        .expect("store main0 tree");
    let main0_snap = Snapshot {
        tree: main0_tree,
        parents: Vec::new(),
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000100 +0000",
            "Spawn <spawn@localhost> 1700000100 +0000",
            "Bootstrap main\n",
        ),
    };
    let main0_digest = cas
        .cas()
        .put_merkle_snapshot(&main0_snap)
        .expect("put main0");
    cas.cas().sync_store().expect("sync main0");
    let seq1 = d6
        .land_main_snapshot(None, &main0_digest, None, "bootstrap main")
        .expect("bootstrap main");
    assert_eq!(seq1, 1);

    let branch = BranchName::new(branch_name).expect("branch");
    store.ensure_branch(&branch, None).expect("ensure_branch");
    PinTestFixture {
        scratch,
        cas_dir,
        cas,
        ledger_pg,
        store,
        main0_snap,
        main0_digest,
        branch,
        project: project.to_string(),
    }
}

fn replay_journal_into_fresh_pg(
    fx: &PinTestFixture,
    schema_name: &str,
) -> Vec<spawn_host::LedgerRef> {
    let restored_cas_dir = fx.scratch.join("cas-restored");
    copy_cas_dir_excluding_fence_and_journal(&fx.cas_dir, &restored_cas_dir);
    let journal_bytes = fs::read(fx.cas.cas().refs_journal_path()).expect("read journal");
    fs::write(restored_cas_dir.join("refs.journal"), journal_bytes).expect("copy journal");
    let restored_cas =
        Arc::new(CasMerkleStore::open(&restored_cas_dir).expect("open restored cas"));
    let restored_pg = Arc::new(PgRefLedger::connect_isolated(schema_name));
    let restored_binding = binding_from_pg(&restored_pg.pg);
    bind_store_gc_fence(&restored_cas, &restored_binding).expect("bind restored fence");
    restored_pg
        .record_snapshot(
            &fx.main0_digest,
            &main0_snap_oid(&fx.cas, &fx.main0_snap),
            &fx.main0_snap.tree,
            &[],
            &fx.project,
            1_700_000_100_000,
        )
        .expect("record restored main0");
    restored_pg
        .land_main_ref(
            &fx.project,
            "main",
            None,
            &fx.main0_digest,
            None,
            "bootstrap",
        )
        .expect("seed restored main");

    reconcile_refs_journal(&restored_cas, restored_pg.as_ref(), 1, "test_pin_reconcile")
        .expect("reconcile pinned refs");
    restored_pg
        .list_refs(Some(&fx.project))
        .expect("restored refs")
}

fn assert_pinned_refs_survive_gc_and_reconcile(
    fx: &PinTestFixture,
    pinned_digest: &Digest,
    accepted_ref: &str,
    committed_digest: &Digest,
) {
    let binding = binding_from_pg(&fx.ledger_pg.pg);
    let seq_now = fx.ledger_pg.pg.latest_ref_log_seq().expect("seq now");
    let gc1 = run_persistent_gc_for_ledger(
        &fx.cas,
        fx.ledger_pg.as_ref(),
        &binding,
        seq_now,
        Duration::ZERO,
    )
    .expect("gc sweep 1");
    let gc2 = run_persistent_gc_for_ledger(
        &fx.cas,
        fx.ledger_pg.as_ref(),
        &binding,
        seq_now,
        Duration::ZERO,
    )
    .expect("gc sweep 2");
    assert_eq!(gc1.roots, 3);
    assert_eq!(gc2.roots, 3);
    assert!(fx.cas.cas().has(pinned_digest));

    let restored_refs = replay_journal_into_fresh_pg(fx, "d6_pin_worker_reconcile");
    assert!(
        restored_refs
            .iter()
            .any(|r| r.name == accepted_ref && r.snapshot == *committed_digest)
    );
}

#[test]
fn pg_d6_pin_worker_head_unmount_remount_roundtrip() {
    let fx = seed_bootstrap_main_and_agent(
        "pin_worker_roundtrip",
        "d6_pin_worker_roundtrip",
        "proj-pin-rt",
        "agent_worker_rt",
    );
    let binding = binding_from_pg(&fx.ledger_pg.pg);
    let d6 = fx.store.d6_workspace();

    let branch_before = fx
        .store
        .branch_head(&fx.branch)
        .expect("branch_head before")
        .expect("seeded branch head");

    let ws = fx.store.mount(&fx.branch).expect("mount");
    let ws_dir = PathBuf::from(ws.path());
    fs::write(ws_dir.join("README.md"), "worker modified\n").expect("modify README");
    fs::write(ws_dir.join("feature.rs"), "pub fn work() -> i32 { 42 }\n").expect("write feature");

    let head_ref = spawn_host::workspace_rules::task_head_ref(77, "head");
    let worker_ref = spawn_host::workspace_rules::worker_head_ref(fx.branch.as_str());

    let pinned1 = fx
        .store
        .pin_worker_head(fx.branch.as_str(), Some(&ws_dir), &[&head_ref])
        .expect("pin dirty workspace")
        .expect("some commit id");
    assert_eq!(
        fx.store
            .branch_head(&fx.branch)
            .expect("branch_head after")
            .expect("branch head"),
        branch_before
    );
    let worker_snap = d6
        .branch_snapshot(&worker_ref)
        .expect("worker_ref lookup")
        .expect("worker_ref exists");
    let task_snap = d6
        .branch_snapshot(&head_ref)
        .expect("task_ref lookup")
        .expect("task_ref exists");
    assert_eq!(worker_snap.git_oid.to_hex(), pinned1.as_str());
    assert_eq!(task_snap.git_oid.to_hex(), pinned1.as_str());

    let seq_after_pin = fx.ledger_pg.pg.latest_ref_log_seq().expect("seq after pin");
    let fence_status =
        check_gc_fence(&fx.cas, &binding, seq_after_pin).expect("gc fence aligned after pin");
    assert_eq!(
        fence_status.pg_latest_ref_seq,
        fence_status.journal_latest_seq
    );

    let pinned_repeat = fx
        .store
        .pin_worker_head(fx.branch.as_str(), Some(&ws_dir), &[&head_ref])
        .expect("repeat pin")
        .expect("some commit id");
    assert_eq!(pinned_repeat, pinned1);
    assert_eq!(
        fx.ledger_pg.pg.latest_ref_log_seq().expect("seq unchanged"),
        seq_after_pin
    );

    let Commit::Created(committed_oid) = fx
        .store
        .checkpoint(&ws, "worker commit checkpoint")
        .expect("checkpoint")
    else {
        panic!("expected new checkpoint commit");
    };
    fx.store.unmount(&ws).expect("unmount");
    assert!(!ws_dir.exists());

    let accepted_ref = spawn_host::workspace_rules::task_head_ref(77, "accepted");
    let pinned_post_unmount = fx
        .store
        .pin_worker_head(fx.branch.as_str(), None, &[&accepted_ref])
        .expect("post-unmount pin matches branch head")
        .expect("branch head retained after unmount");
    assert_eq!(pinned_post_unmount, committed_oid);

    let reviewer = BranchName::new("agent_reviewer").expect("reviewer branch");
    fx.store
        .ensure_branch(&reviewer, Some(pinned1.as_str()))
        .expect("fork from earlier worker CommitId");
    let review_ws = fx.store.mount(&reviewer).expect("mount reviewer");
    let review_dir = PathBuf::from(review_ws.path());
    assert_eq!(
        fs::read_to_string(review_dir.join("README.md")).expect("read remounted README"),
        "worker modified\n"
    );
    assert_eq!(
        fs::read_to_string(review_dir.join("feature.rs")).expect("read remounted feature"),
        "pub fn work() -> i32 { 42 }\n"
    );
    fx.store.unmount(&review_ws).expect("unmount reviewer");

    let committed_snap = d6
        .branch_snapshot(fx.branch.as_str())
        .expect("branch snap")
        .expect("branch exists");
    assert_pinned_refs_survive_gc_and_reconcile(
        &fx,
        &worker_snap.id,
        &accepted_ref,
        &committed_snap.id,
    );
}

fn main0_snap_oid(cas: &CasMerkleStore, snap: &Snapshot) -> GitOid {
    cas.project_snapshot_oid(snap, &[]).expect("main0 oid")
}

fn seed_inner_git_repo(ws_dir: &Path) {
    let run_git = |args: &[&str]| {
        let out = test_git_command()
            .current_dir(ws_dir)
            .args(args)
            .output()
            .expect("run test_git_command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q", "-b", "work"]);
    run_git(&["config", "user.name", "Worker"]);
    run_git(&["config", "user.email", "worker@spawn.local"]);
    fs::write(ws_dir.join("committed.rs"), "pub fn a() -> i32 { 1 }\n").expect("write committed");
    run_git(&["add", "committed.rs"]);
    run_git(&["commit", "-qm", "worker inner commit"]);
    fs::write(ws_dir.join("uncommitted.rs"), "pub fn b() -> i32 { 2 }\n").expect("write dirty");
    fs::write(ws_dir.join(".git/info/exclude"), "scratch.tmp\n").expect("write info exclude");
    fs::write(ws_dir.join("scratch.tmp"), "ignore me\n").expect("write scratch.tmp");
}

#[test]
fn pg_d6_pin_worker_head_local_git_boundary() {
    let scratch = Scratch::new("pin_worker_git_boundary");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger_pg = Arc::new(PgRefLedger::connect_isolated("d6_pin_worker_git_boundary"));
    let binding = binding_from_pg(&ledger_pg.pg);
    bind_store_gc_fence(&cas, &binding).expect("bind gc fence");

    let dyn_ledger: DynRefLedger = ledger_pg;
    let store = LocalWorkspaceStore::d6(
        "proj-pin-boundary",
        scratch.join("work"),
        D6StoreOptions::new(cas.clone(), dyn_ledger, spawn_host::DEFAULT_MAX_FILE_BYTES),
    );
    let d6 = store.d6_workspace();

    let branch = BranchName::new("agent_git_bound").expect("branch");
    store.ensure_branch(&branch, None).expect("ensure_branch");
    let ws = store.mount(&branch).expect("mount");
    let ws_dir = PathBuf::from(ws.path());

    let outside = scratch.join("outside.git");
    fs::create_dir_all(&outside).expect("mkdir outside");
    fs::write(outside.join("secret.txt"), "do not leak into CAS\n").expect("write outside secret");
    seed_inner_git_repo(&ws_dir);

    let task_ref = spawn_host::workspace_rules::task_head_ref(88, "head");
    let commit = store
        .pin_worker_head(branch.as_str(), Some(&ws_dir), &[&task_ref])
        .expect("pin with inner .git dir")
        .expect("pinned commit");
    let worker_snap = d6
        .branch_snapshot(&spawn_host::workspace_rules::worker_head_ref(
            branch.as_str(),
        ))
        .expect("worker snap")
        .expect("present");
    assert_eq!(worker_snap.git_oid.to_hex(), commit.as_str());

    let flat = cas.flatten_tree(&worker_snap.tree).expect("flatten tree");
    assert!(flat.contains_key(b"committed.rs".as_slice()));
    assert!(flat.contains_key(b"uncommitted.rs".as_slice()));
    assert!(!flat.contains_key(b"scratch.tmp".as_slice()));
    assert!(
        flat.keys()
            .all(|p| p != b".git" && !p.starts_with(b".git/"))
    );

    // Replace inner `.git` with an arbitrary `gitdir:` file: D6 never follows `.git` pointers,
    // so both checkpoint and pin_worker_head treat workspace files identically without leaking `.git`.
    fs::remove_dir_all(ws_dir.join(".git")).expect("remove inner .git dir");
    fs::write(
        ws_dir.join(".git"),
        format!("gitdir: {}\n", outside.display()),
    )
    .expect("gitdir");
    fs::write(ws_dir.join("after_gitfile.rs"), "pub fn c() -> i32 { 3 }\n")
        .expect("write after gitdir");
    store
        .checkpoint(&ws, "checkpoint ignores gitdir file")
        .expect("checkpoint succeeds with gitdir pointer file");
    let pin_with_gitfile = store
        .pin_worker_head(branch.as_str(), Some(&ws_dir), &[&task_ref])
        .expect("pin_worker_head matches checkpoint behavior on gitdir file")
        .expect("pinned commit");
    let after_snap = d6
        .branch_snapshot(&task_ref)
        .expect("task snap")
        .expect("present");
    assert_eq!(after_snap.git_oid.to_hex(), pin_with_gitfile.as_str());
    let flat_after = cas.flatten_tree(&after_snap.tree).expect("flatten after");
    assert!(flat_after.contains_key(b"after_gitfile.rs".as_slice()));
    assert!(!flat_after.contains_key(b"secret.txt".as_slice()));
    assert!(
        flat_after
            .keys()
            .all(|p| p != b".git" && !p.starts_with(b".git/"))
    );

    // Symlink `.git` is still refused fail-closed by the workspace scanner, while unmount cleans up.
    fs::remove_file(ws_dir.join(".git")).expect("remove gitdir file");
    std::os::unix::fs::symlink(&outside, ws_dir.join(".git")).expect("symlink .git");
    let sym_err = store
        .pin_worker_head(branch.as_str(), Some(&ws_dir), &[])
        .unwrap_err();
    assert!(
        sym_err.to_string().contains(".git") && sym_err.to_string().contains("symlink"),
        "{sym_err}"
    );
    store
        .unmount(&ws)
        .expect("unmount tolerates symlink .git cleanup");
}

#[test]
fn pg_d6_pin_worker_head_discard_does_not_leak_previous_task_into_new_task() {
    let fx = seed_bootstrap_main_and_agent(
        "pin_worker_discard",
        "d6_pin_worker_discard",
        "proj-pin-discard",
        "agent_reuse",
    );
    let d6 = fx.store.d6_workspace();
    let main_snap = d6.main_snapshot().expect("main").expect("main seeded");
    assert_eq!(main_snap.id, fx.main0_digest);

    // Task 601 runs on agent_reuse and pins old_task.rs without landing to branch.
    let ws1 = fx.store.mount(&fx.branch).expect("mount task 601");
    let dir1 = PathBuf::from(ws1.path());
    fs::write(dir1.join("old_task.rs"), "pub fn old_work() -> i32 { 1 }\n")
        .expect("write old_task.rs");
    let old_ref = spawn_host::workspace_rules::task_head_ref(601, "head");
    let old_pin = fx
        .store
        .pin_worker_head(fx.branch.as_str(), Some(&dir1), &[&old_ref])
        .expect("pin task 601")
        .expect("old pin commit");
    let worker_ref = spawn_host::workspace_rules::worker_head_ref(fx.branch.as_str());
    let worker_after_601 = d6
        .branch_snapshot(&worker_ref)
        .expect("worker snap")
        .expect("exists");
    assert_eq!(worker_after_601.git_oid.to_hex(), old_pin.as_str());

    // Discard resets worker ref back to branch head and drops the old workspace.
    d6.discard(&ws1).expect("discard task 601");
    assert_eq!(
        d6.branch_snapshot(&worker_ref)
            .expect("worker after discard")
            .expect("present")
            .id,
        fx.main0_digest
    );

    // Even with a stale worker ref left behind, `directory=None` MUST pin branch head (`main0`).
    fx.ledger_pg
        .cas_ref(
            &fx.project,
            &worker_ref,
            spawn_host::D6RefKind::Branch,
            Some(&fx.main0_digest),
            &worker_after_601.id,
            "simulate stale worker ref",
        )
        .expect("set stale worker ref");
    let stale_acc_ref = spawn_host::workspace_rules::task_head_ref(602, "accepted");
    let no_dir_pin = fx
        .store
        .pin_worker_head(fx.branch.as_str(), None, &[&stale_acc_ref])
        .expect("pin 602 without directory")
        .expect("commit");
    assert_eq!(no_dir_pin.as_str(), main_snap.git_oid.to_hex());
    let snap_602_acc = d6
        .branch_snapshot(&stale_acc_ref)
        .expect("602 acc")
        .expect("exists");
    assert_eq!(snap_602_acc.id, fx.main0_digest);
    assert!(
        !fx.cas
            .flatten_tree(&snap_602_acc.tree)
            .expect("flatten 602")
            .contains_key(b"old_task.rs".as_slice())
    );

    // With a live directory too, the new commit must parent from `branch` (`main0`), never task 601.
    fx.ledger_pg
        .cas_ref(
            &fx.project,
            &worker_ref,
            spawn_host::D6RefKind::Branch,
            Some(&fx.main0_digest),
            &worker_after_601.id,
            "simulate stale worker ref before mounted task",
        )
        .expect("set stale worker ref 2");

    let ws2 = fx.store.mount(&fx.branch).expect("mount task 603");
    let dir2 = PathBuf::from(ws2.path());
    assert!(!dir2.join("old_task.rs").exists());
    fs::write(dir2.join("new_task.rs"), "pub fn new_work() -> i32 { 2 }\n")
        .expect("write new_task.rs");
    let ref_603 = spawn_host::workspace_rules::task_head_ref(603, "head");
    let pin_603 = fx
        .store
        .pin_worker_head(fx.branch.as_str(), Some(&dir2), &[&ref_603])
        .expect("pin task 603")
        .expect("603 commit");
    let snap_603 = d6
        .branch_snapshot(&ref_603)
        .expect("603 snap")
        .expect("exists");
    assert_eq!(snap_603.git_oid.to_hex(), pin_603.as_str());
    assert_eq!(snap_603.parents, vec![fx.main0_digest.clone()]);
    let flat_603 = fx.cas.flatten_tree(&snap_603.tree).expect("flatten 603");
    assert!(flat_603.contains_key(b"new_task.rs".as_slice()));
    assert!(!flat_603.contains_key(b"old_task.rs".as_slice()));
    fx.store.unmount(&ws2).expect("unmount task 603");
}

fn run_with_blocked_journal_once<F: FnOnce()>(journal_path: &Path, backup_path: &Path, op: F) {
    fs::copy(journal_path, backup_path).expect("backup refs.journal");
    fs::remove_file(journal_path).expect("rm refs.journal");
    fs::create_dir_all(journal_path).expect("inject directory at refs.journal");
    op();
    fs::remove_dir_all(journal_path).expect("remove blocker dir");
    fs::copy(backup_path, journal_path).expect("restore refs.journal");
}

#[test]
fn pg_d6_pin_worker_head_retries_heal_missing_refs_journal_entry() {
    let fx = seed_bootstrap_main_and_agent(
        "pin_worker_half_write",
        "d6_pin_worker_half_write",
        "proj-pin-heal",
        "agent_heal",
    );
    let binding = binding_from_pg(&fx.ledger_pg.pg);
    let d6 = fx.store.d6_workspace();
    let journal_path = fx.cas.cas().refs_journal_path();
    let journal_backup = fx.scratch.join("refs.journal.bak");

    let task_ref_none = spawn_host::workspace_rules::task_head_ref(901, "accepted");
    run_with_blocked_journal_once(&journal_path, &journal_backup, || {
        let half_err = fx
            .store
            .pin_worker_head(fx.branch.as_str(), None, &[&task_ref_none])
            .unwrap_err();
        assert!(!half_err.to_string().is_empty());
    });

    let worker_ref = spawn_host::workspace_rules::worker_head_ref(fx.branch.as_str());
    assert!(
        d6.branch_snapshot(&worker_ref)
            .expect("pg worker")
            .is_some()
    );
    assert!(
        !fx.cas
            .cas()
            .read_ref_journal()
            .expect("read journal")
            .iter()
            .any(|e| e.name == worker_ref)
    );

    let healed_commit = fx
        .store
        .pin_worker_head(fx.branch.as_str(), None, &[&task_ref_none])
        .expect("retry heals refs.journal")
        .expect("commit");
    assert_eq!(
        healed_commit.as_str(),
        main0_snap_oid(&fx.cas, &fx.main0_snap).to_hex()
    );
    let seq_healed = fx.ledger_pg.pg.latest_ref_log_seq().expect("seq healed");
    check_gc_fence(&fx.cas, &binding, seq_healed).expect("gc fence aligned after heal");

    fx.store
        .pin_worker_head(fx.branch.as_str(), None, &[&task_ref_none])
        .expect("repeat after heal");
    assert_eq!(
        fx.ledger_pg.pg.latest_ref_log_seq().expect("seq unchanged"),
        seq_healed
    );

    // Dirty publish half-write retry also heals worker_ref + task_ref_dirty cleanly.
    let ws = fx.store.mount(&fx.branch).expect("mount heal dirty");
    let ws_dir = PathBuf::from(ws.path());
    fs::write(ws_dir.join("heal_dirty.rs"), "pub fn heal() -> i32 { 7 }\n").expect("write dirty");
    let task_ref_dirty = spawn_host::workspace_rules::task_head_ref(902, "head");
    run_with_blocked_journal_once(&journal_path, &journal_backup, || {
        let _err = fx
            .store
            .pin_worker_head(fx.branch.as_str(), Some(&ws_dir), &[&task_ref_dirty])
            .unwrap_err();
    });

    let dirty_commit = fx
        .store
        .pin_worker_head(fx.branch.as_str(), Some(&ws_dir), &[&task_ref_dirty])
        .expect("dirty retry heals refs.journal")
        .expect("dirty commit");
    let dirty_snap = d6
        .branch_snapshot(&worker_ref)
        .expect("worker dirty snap")
        .expect("present");
    assert_eq!(dirty_snap.git_oid.to_hex(), dirty_commit.as_str());
    check_gc_fence(
        &fx.cas,
        &binding,
        fx.ledger_pg.pg.latest_ref_log_seq().expect("seq healed 2"),
    )
    .expect("gc fence aligned after dirty heal");
    fx.store.unmount(&ws).expect("unmount heal dirty");

    let restored_refs = replay_journal_into_fresh_pg(&fx, "d6_pin_worker_heal_restore");
    for (ref_name, expected_snap) in [
        (worker_ref.as_str(), &dirty_snap.id),
        (task_ref_none.as_str(), &fx.main0_digest),
        (task_ref_dirty.as_str(), &dirty_snap.id),
    ] {
        assert!(
            restored_refs
                .iter()
                .any(|r| r.name == ref_name && r.snapshot == *expected_snap),
            "missing healed {ref_name} after reconcile"
        );
    }
}

#[test]
fn pg_d6_pin_worker_head_half_write_then_branch_move_keeps_journal_chain_valid() {
    let fx = seed_bootstrap_main_and_agent(
        "pin_worker_half_write_move",
        "d6_pin_worker_half_write_move",
        "proj-pin-move",
        "agent_move",
    );
    let d6 = fx.store.d6_workspace();
    let ws = fx.store.mount(&fx.branch).expect("mount agent_move");
    let ws_dir = PathBuf::from(ws.path());
    let worker_ref = spawn_host::workspace_rules::worker_head_ref(fx.branch.as_str());
    let task_ref = spawn_host::workspace_rules::task_head_ref(910, "accepted");

    fs::write(ws_dir.join("step.txt"), "b0\n").expect("write b0");
    let Commit::Created(b0) = fx.store.checkpoint(&ws, "ckpt b0").expect("ckpt b0") else {
        panic!("expected Created b0");
    };
    let b0_snap = d6
        .branch_snapshot(fx.branch.as_str())
        .expect("b0 snap")
        .expect("present");
    let p0 = fx
        .store
        .pin_worker_head(fx.branch.as_str(), None, &[&task_ref])
        .expect("pin b0")
        .expect("commit b0");
    assert_eq!(p0, b0);

    fs::write(ws_dir.join("step.txt"), "b1\n").expect("write b1");
    let Commit::Created(b1) = fx.store.checkpoint(&ws, "ckpt b1").expect("ckpt b1") else {
        panic!("expected Created b1");
    };
    let b1_snap = d6
        .branch_snapshot(fx.branch.as_str())
        .expect("b1 snap")
        .expect("present");
    // Simulate a half-write crash between PG `cas_ref` (B0 -> B1) and `refs.journal` append.
    for ref_name in [&worker_ref, &task_ref] {
        fx.ledger_pg
            .cas_ref(
                &fx.project,
                ref_name,
                D6RefKind::Branch,
                Some(&b0_snap.id),
                &b1_snap.id,
                "d6:pin_worker_head",
            )
            .expect("simulate pg half-write B0 -> B1");
        assert_eq!(
            d6.branch_snapshot(ref_name)
                .expect("snap after half write")
                .expect("present")
                .id,
            b1_snap.id
        );
    }

    fs::write(ws_dir.join("step.txt"), "b2\n").expect("write b2");
    let Commit::Created(b2) = fx.store.checkpoint(&ws, "ckpt b2").expect("ckpt b2") else {
        panic!("expected Created b2");
    };
    let b2_snap = d6
        .branch_snapshot(fx.branch.as_str())
        .expect("b2 snap")
        .expect("present");
    assert_ne!(b1, b2);

    let p2 = fx
        .store
        .pin_worker_head(fx.branch.as_str(), None, &[&task_ref])
        .expect("retry pin at b2 heals journal before advancing")
        .expect("commit b2");
    assert_eq!(p2, b2);
    fx.store.unmount(&ws).expect("unmount agent_move");

    let suffix = fx
        .cas
        .cas()
        .reconcile_entries_after(1)
        .expect("reconcile_entries_after(1) must keep valid fast-forward chain");
    assert!(!suffix.is_empty());

    let restored_refs = replay_journal_into_fresh_pg(&fx, "d6_pin_worker_move_restore");
    for expected_ref in [worker_ref.as_str(), task_ref.as_str()] {
        assert!(
            restored_refs
                .iter()
                .any(|r| r.name == expected_ref && r.snapshot == b2_snap.id),
            "expected {expected_ref} at B2 in replayed PG ledger"
        );
    }
}

#[test]
fn pg_d6_concurrent_checkpoint_pin_and_discard_keep_refs_journal_strictly_monotonic() {
    let fx = seed_bootstrap_main_and_agent(
        "pin_worker_concurrent_seq",
        "d6_pin_worker_concurrent_seq",
        "proj-pin-conc",
        "agent_conc_base",
    );
    let threads = 6usize;
    let branches: Vec<BranchName> = (0..threads)
        .map(|idx| BranchName::new(format!("agent_conc_{idx}")).expect("branch"))
        .collect();
    for branch in &branches {
        fx.store.ensure_branch(branch, None).expect("ensure_branch");
    }

    let barrier = std::sync::Barrier::new(threads);
    std::thread::scope(|scope| {
        for (idx, branch) in branches.iter().enumerate() {
            let fx = &fx;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                let task_id = 950 + i64::try_from(idx).expect("thread index");
                let task_ref = spawn_host::workspace_rules::task_head_ref(task_id, "head");
                for round in 0..3 {
                    let ws = fx.store.mount(branch).expect("mount");
                    let ws_dir = PathBuf::from(ws.path());
                    fs::write(ws_dir.join("work.txt"), format!("t{idx}-r{round}-a\n"))
                        .expect("write a");
                    assert!(matches!(
                        fx.store
                            .checkpoint(&ws, &format!("ckpt {idx}/{round}"))
                            .expect("ckpt"),
                        Commit::Created(_)
                    ));
                    fs::write(ws_dir.join("work.txt"), format!("t{idx}-r{round}-b\n"))
                        .expect("write b");
                    fx.store
                        .pin_worker_head(branch.as_str(), Some(&ws_dir), &[&task_ref])
                        .expect("pin dirty")
                        .expect("dirty commit");
                    fx.store
                        .pin_worker_head(branch.as_str(), None, &[&task_ref])
                        .expect("pin clean")
                        .expect("clean commit");
                    fx.store.discard(&ws).expect("discard");
                }
            });
        }
    });

    let entries = fx.cas.cas().read_ref_journal().expect("read journal");
    assert!(
        entries.len() > 20,
        "expected >= 20 entries, got {}",
        entries.len()
    );
    assert!(
        entries.windows(2).all(|w| w[1].seq > w[0].seq),
        "non-monotonic seq in refs.journal"
    );
    let suffix = fx
        .cas
        .cas()
        .reconcile_entries_after(1)
        .expect("reconcile_entries_after(1) succeeds");
    assert!(!suffix.is_empty());

    let binding = binding_from_pg(&fx.ledger_pg.pg);
    let pg_seq = fx.ledger_pg.pg.latest_ref_log_seq().expect("pg seq");
    let fence = check_gc_fence(&fx.cas, &binding, pg_seq).expect("gc fence aligned");
    assert_eq!(fence.pg_latest_ref_seq, fence.journal_latest_seq);

    let live: std::collections::BTreeMap<String, Digest> = fx
        .ledger_pg
        .list_refs(Some(&fx.project))
        .expect("list live refs")
        .into_iter()
        .map(|r| (r.name, r.snapshot))
        .collect();
    let restored: std::collections::BTreeMap<String, Digest> =
        replay_journal_into_fresh_pg(&fx, "d6_pin_worker_concurrent_restore")
            .into_iter()
            .map(|r| (r.name, r.snapshot))
            .collect();
    assert_eq!(restored, live);
}

#[test]
fn d6_workspace_native_writes_produce_commit_v2_without_compat_body() {
    let scratch = Scratch::new("native_v2");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("d6_native_commit_v2"));
    let clock_ms = Arc::new(AtomicI64::new(1_700_200_000_000));
    let clk = clock_ms.clone();
    let d6_root = scratch.join("ws");

    let ws_store = D6Workspace::new(
        "proj-native-v2",
        &d6_root,
        cas.clone(),
        ledger.clone(),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
    .with_clock_ms(Arc::new(move || clk.fetch_add(1_000, Ordering::Relaxed)));
    let branch = BranchName::new("agent_v2").expect("branch name");
    let (main0, ws) = verify_native_v2_branch_commits(&cas, &ws_store, &branch);
    verify_native_v2_land_merge_set_aside_and_compat(
        &cas, &ledger, &ws_store, &branch, &ws, &main0, &clock_ms,
    );
}

fn verify_native_v2_branch_commits(
    cas: &CasMerkleStore,
    ws_store: &D6Workspace<PgRefLedger>,
    branch: &BranchName,
) -> (LedgerSnapshot, WorkspaceId) {
    ws_store.ensure_branch(branch, None).expect("ensure branch");
    let main0 = ws_store.main_snapshot().expect("main").expect("seeded");
    assert!(matches!(
        cas.cas().get_commit_object(&main0.id).expect("read seed"),
        CommitObject::V2(ref c)
            if c.git_compat_body.is_none()
                && c.intent.origin == CommitOrigin::Import {}
                && matches!(c.actor, CommitActor::System { .. })
    ));

    let ws = ws_store.mount(branch).expect("mount");
    let ws_dir = PathBuf::from(ws.path());
    fs::write(ws_dir.join("alpha.txt"), "hello v2\n").expect("write alpha");
    let ckpt = ws_store
        .checkpoint(&ws, "native checkpoint\r\n")
        .expect("checkpoint");
    assert!(matches!(ckpt, Commit::Created(_)));
    let head1 = ws_store
        .branch_snapshot(branch.as_str())
        .expect("snap")
        .expect("present");
    assert!(matches!(
        cas.cas().get_commit_object(&head1.id).expect("read head1"),
        CommitObject::V2(ref c)
            if c.git_compat_body.is_none()
                && c.intent.origin
                    == CommitOrigin::Work {
                        change: WorkChange::Edit,
                        boundary: WorkBoundary::Checkpoint,
                    }
    ));

    fs::write(ws_dir.join("beta.txt"), "typed commit v2\n").expect("write beta");
    let typed_actor = CommitActor::Agent {
        id: "agent_v2".to_string(),
        execution_id: Some("exec-v2-1".to_string()),
        model_label: Some("gpt-test".to_string()),
        preset_id: Some("coder".to_string()),
    };
    let typed_intent = CommitIntent {
        origin: CommitOrigin::Work {
            change: WorkChange::Edit,
            boundary: WorkBoundary::Submit,
        },
        task_id: Some(42),
        transcript_ref: Some("transcript://42".to_string()),
        message: "typed submit commit".to_string(),
    };
    let c_v2 = ws_store
        .commit_v2(&ws, &typed_actor, &typed_intent, "d6:commit_v2")
        .expect("commit_v2");
    assert!(matches!(c_v2, Commit::Created(_)));
    let head2 = ws_store
        .branch_snapshot(branch.as_str())
        .expect("head2")
        .expect("present");
    let obj2 = cas.cas().get_commit_object(&head2.id).expect("read head2");
    assert!(matches!(
        obj2,
        CommitObject::V2(ref c)
            if c.git_compat_body.is_none()
                && c.actor == typed_actor
                && c.intent == typed_intent
    ));

    fs::write(ws_dir.join("dirty.txt"), "dirty pin\n").expect("write dirty");
    let pinned = ws_store
        .pin_worker_head(branch.as_str(), Some(&ws_dir), &[])
        .expect("pin")
        .expect("pinned");
    let worker_ref = spawn_host::workspace_rules::worker_head_ref(branch.as_str());
    let worker_snap = ws_store
        .branch_snapshot(&worker_ref)
        .expect("worker snap")
        .expect("present");
    assert_eq!(worker_snap.git_oid.to_hex(), pinned.as_str());
    assert!(matches!(
        cas.cas()
            .get_commit_object(&worker_snap.id)
            .expect("read worker snap"),
        CommitObject::V2(ref c)
            if c.git_compat_body.is_none()
                && c.intent.origin
                    == CommitOrigin::Work {
                        change: WorkChange::Edit,
                        boundary: WorkBoundary::Submit,
                    }
    ));
    (main0, ws)
}

fn publish_test_v2_main(
    cas: &CasMerkleStore,
    ledger: &PgRefLedger,
    main0: &LedgerSnapshot,
    clock_ms: &AtomicI64,
) {
    let (main_blob, main_sz) = cas.put_bytes_blob(b"main update\n").expect("main blob");
    let next_main_tree = cas
        .apply_mutations(
            &main0.tree,
            &[TreeMutation::Upsert {
                path: vec![b"MAIN.md".to_vec()],
                kind: TreeEntryKind::File,
                id: main_blob.as_bytes(),
                size: main_sz,
            }],
        )
        .expect("next main tree");
    let main_actor = CommitActor::System {
        id: "integrator".to_string(),
    };
    let main_intent = CommitIntent {
        origin: CommitOrigin::Land {},
        task_id: None,
        transcript_ref: None,
        message: "land main doc".to_string(),
    };
    let at_ms = clock_ms.fetch_add(1_000, Ordering::Relaxed);
    let candidate = spawn_cas::CommitV2 {
        tree: next_main_tree.clone(),
        parents: vec![main0.id.clone()],
        at_ms,
        actor: main_actor.clone(),
        intent: main_intent.clone(),
        git_compat_body: None,
    };
    let pre_main_oid = cas
        .project_commit_object_oid(&CommitObject::V2(candidate.clone()), &[main0.git_oid])
        .expect("project oid");
    let task_id = setup_accepted_task(
        &ledger.pg,
        "/tmp/proj-native-v2.git",
        "proj-native-v2",
        &main0.git_oid,
        &pre_main_oid,
    );
    let main1 = cas
        .publish_commit_v2(
            ledger,
            &spawn_host::cas_merkle::PublishCommitV2Request {
                project: "proj-native-v2",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: Some(&main0.id),
                tree: &next_main_tree,
                parents: std::slice::from_ref(&main0.id),
                created_at_ms: at_ms,
                actor: &main_actor,
                intent: &main_intent,
                git_compat_body: None,
                reason: "d6:test_land",
                landing_task_id: Some(task_id),
            },
        )
        .expect("publish v2 main");
    assert_eq!(main1.git_oid, pre_main_oid);
}

fn verify_native_v2_land_merge_set_aside_and_compat(
    cas: &CasMerkleStore,
    ledger: &PgRefLedger,
    ws_store: &D6Workspace<PgRefLedger>,
    branch: &BranchName,
    ws: &WorkspaceId,
    main0: &LedgerSnapshot,
    clock_ms: &AtomicI64,
) {
    let ws_dir = PathBuf::from(ws.path());
    publish_test_v2_main(cas, ledger, main0, clock_ms);

    let merged = ws_store.merge_base(ws).expect("merge_base");
    assert!(matches!(merged, BaseMerge::Merged { .. }));
    let head3 = ws_store
        .branch_snapshot(branch.as_str())
        .expect("head3")
        .expect("present");
    assert!(matches!(
        cas.cas().get_commit_object(&head3.id).expect("read head3"),
        CommitObject::V2(ref c)
            if c.git_compat_body.is_none()
                && c.intent.origin
                    == CommitOrigin::Work {
                        change: WorkChange::Derive,
                        boundary: WorkBoundary::Checkpoint,
                    }
    ));

    let sa = ws_store
        .set_aside(branch, None, "set aside v2 work")
        .expect("set_aside");
    assert!(matches!(sa, SetAside::Created { .. }));
    let head4 = ws_store
        .branch_snapshot(branch.as_str())
        .expect("head4")
        .expect("present");
    assert!(matches!(
        cas.cas().get_commit_object(&head4.id).expect("read head4"),
        CommitObject::V2(ref c)
            if c.git_compat_body.is_none()
                && c.intent.origin
                    == CommitOrigin::Work {
                        change: WorkChange::Revert,
                        boundary: WorkBoundary::Checkpoint,
                    }
    ));

    fs::write(ws_dir.join("compat.txt"), "legacy body\n").expect("write compat");
    let compat_body = format_commit_body(
        "Compat <c@spawn.local> 1700200100 +0000",
        "Compat <c@spawn.local> 1700200100 +0000",
        "compat commit\n",
    );
    let compat = ws_store
        .commit_with_body(ws, &compat_body, 1_700_200_100_000, "d6:compat")
        .expect("commit_with_body");
    assert!(matches!(compat, Commit::Created(_)));
    let head5 = ws_store
        .branch_snapshot(branch.as_str())
        .expect("head5")
        .expect("present");
    assert!(matches!(
        cas.cas().get_commit_object(&head5.id).expect("read head5"),
        CommitObject::V1(_)
    ));
}

/// Deterministic incompressible-ish payload of `len` bytes with a per-run
/// multiplier so the two chunked fixtures (workspace file, context bundle)
/// have distinct chunk digests.
fn r2_checkpoint_payload(multiplier: u64, add: u64, len: usize) -> Vec<u8> {
    (0..len as u64)
        .map(|i| {
            u8::try_from((i.wrapping_mul(multiplier).wrapping_add(add)) % 251)
                .expect("byte in 0..250")
        })
        .collect()
}

/// PR#399 R2 P1 #2: the real `spawn_node_gw_checkpoint` transaction pins a
/// remote-checkpoint recovery graph in the D6 ledger — a `remote-ckpt/<job>`
/// `wip` ref naming the checkpoint snapshot (ordinary ref-root walk) plus the
/// checkpoint row's five digest columns advertised as extra GC blob roots by
/// `PostgresStore::list_remote_checkpoint_gc_roots`. Two persistent GC sweeps
/// with zero grace must keep the entire graph verifiable and reconstructible:
/// a chunked workspace file reached through ref→snapshot→tree→File expansion,
/// and a chunked context bundle / plain transcript tail reached ONLY through
/// the extra-root expansion. An unreferenced decoy is marked on sweep 1 and
/// collected on sweep 2 (the two-consecutive-round gate).
#[test]
#[expect(clippy::too_many_lines)]
fn pr399_r2_pg_remote_checkpoint_graph_survives_two_gc_sweeps() {
    let scratch = Scratch::new("pr399_r2_ckpt_gc");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("r2_ckpt_gc_roots"));
    let binding = binding_from_pg(&ledger.pg);
    bind_store_gc_fence(&cas, &binding).expect("bind gc fence");

    // --- Checkpoint recovery graph in the CAS ------------------------------
    // Workspace tree: a small state file plus a >4 MiB chunked file whose
    // chunks/index are reached by the ref-root tree walk.
    let state_bytes = b"{\"phase\":\"turn_end\",\"turn_seq\":1}\n".to_vec();
    let (state_id, state_sz) = cas.put_bytes_blob(&state_bytes).expect("state blob");
    let ws_payload = r2_checkpoint_payload(31, 7, 4_718_592);
    let (ws_file_id, ws_len) = cas
        .put_bytes_blob(&ws_payload)
        .expect("chunked workspace file");
    assert!(
        cas.cas().chunk_index_path(&ws_file_id).is_file(),
        "the 4.7 MiB workspace file must be chunked"
    );
    let ws_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file(b"state.json".to_vec(), &state_id, state_sz),
                TreeEntry::file(b"workspace-large.bin".to_vec(), &ws_file_id, ws_len),
            ])
            .expect("workspace tree"),
        )
        .expect("put workspace tree");

    // Parent snapshot lineage, also named in the checkpoint row's parent column.
    let parent_bytes = b"parent checkpoint workspace state\n".to_vec();
    let (parent_state_id, parent_state_sz) = cas
        .put_bytes_blob(&parent_bytes)
        .expect("parent state blob");
    let parent_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"parent.txt".to_vec(),
                &parent_state_id,
                parent_state_sz,
            )])
            .expect("parent tree"),
        )
        .expect("put parent tree");
    let parent_snap = Snapshot {
        tree: parent_tree.clone(),
        parents: Vec::new(),
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000100 +0000",
            "Spawn <spawn@localhost> 1700000100 +0000",
            "remote checkpoint parent\n",
        ),
    };
    let parent_snap_digest = cas
        .cas()
        .put_merkle_snapshot(&parent_snap)
        .expect("put parent snapshot");

    // The checkpoint's own snapshot roots the workspace tree and the parent.
    let ckpt_snap = Snapshot {
        tree: ws_tree.clone(),
        parents: vec![parent_snap_digest.clone()],
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000200 +0000",
            "Spawn <spawn@localhost> 1700000200 +0000",
            "remote checkpoint turn 1\n",
        ),
    };
    let snap_digest = cas
        .cas()
        .put_merkle_snapshot(&ckpt_snap)
        .expect("put checkpoint snapshot");
    cas.cas().sync_store().expect("sync checkpoint graph");

    // Recovery artifacts advertised ONLY by the checkpoint row's digest
    // columns: a chunked context bundle (exercises extra-root chunk-index
    // expansion) and a plain transcript tail. Neither appears in any tree.
    let bundle_payload = r2_checkpoint_payload(17, 11, 5_000_000);
    let (bundle_digest, bundle_len) = cas
        .put_bytes_blob(&bundle_payload)
        .expect("chunked context bundle");
    assert!(
        cas.cas().chunk_index_path(&bundle_digest).is_file(),
        "the 5 MiB context bundle must be chunked"
    );
    let tail_bytes = b"transcript tail: turn 1 assistant summary ...\n".to_vec();
    let (tail_digest, tail_len) = cas.put_bytes_blob(&tail_bytes).expect("tail blob");
    assert_eq!(tail_len, u64::try_from(tail_bytes.len()).expect("tail len"));

    // An unreferenced decoy the two sweeps must collect.
    let decoy_bytes = b"decoy-unreferenced-pr399-r2-gc\n".to_vec();
    let (decoy_digest, _decoy_len) = cas.put_bytes_blob(&decoy_bytes).expect("decoy blob");

    // --- Real PG checkpoint transaction: enroll node, grant job, checkpoint --
    let pg = &ledger.pg;
    let node_name = "n_r2_gc_ckpt";
    let boot_id = format!("{:016x}8796a5b4c3d2e1f0", 1_u64);
    let spec_sha = "b".repeat(64);
    let token = [81_u8; 32];
    let pubkey = [82_u8; 32];
    pg.node_enroll_token(node_name, None, &token, 600_000)
        .expect("enroll token");
    let enrolled = pg
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot_id,
                spec_sha256: &spec_sha,
                spec: &json!({"v": 1, "name": node_name, "holds": {}}),
            },
            |answer| answer["ok"] == true,
        )
        .expect("node enroll");
    assert!(
        enrolled.committed,
        "enroll must commit: {}",
        enrolled.answer
    );
    let node_id = enrolled.answer["node_id"]
        .as_str()
        .expect("node id")
        .to_string();

    // Seq-1 idle beat establishes the node beat state (zero capacity grant).
    let warm_beat = json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": {"gate_sandbox": {"free": 0, "total": 0}},
        "tmpfs_budget_mb": {"free": 0, "total": 0},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
    });
    pg.node_gw_beat(&node_id, &boot_id, 1, &warm_beat, |_| true)
        .expect("warm beat");

    let job_id = "job-r2-gc-ckpt-01";
    pg.remote_job_enqueue(&RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"inputs": {}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::new(),
        base_commit: None,
        max_attempts: Some(1),
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    })
    .expect("enqueue checkpoint job");

    // Seq-2 capacity beat wins the grant at lease epoch 1.
    let grant_beat = json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": {"gate_sandbox": {"free": 1, "total": 1}},
        "tmpfs_budget_mb": {"free": 1000, "total": 1000},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
    });
    let grant = pg
        .node_gw_beat(&node_id, &boot_id, 2, &grant_beat, |_| true)
        .expect("grant beat");
    let epoch = grant.answer["grants"]
        .as_array()
        .expect("grants array")
        .iter()
        .find(|g| g["job_id"].as_str() == Some(job_id))
        .map(|g| g["lease_epoch"].as_i64().expect("lease epoch"))
        .expect("checkpoint job granted");
    assert_eq!(epoch, 1, "first grant advances the row from epoch 0 to 1");

    let checkpoint = json!({
        "turn_seq": 1,
        "snapshot_digest": snap_digest.to_string(),
        "tree_digest": ws_tree.to_string(),
        "parent_snapshot_digest": parent_snap_digest.to_string(),
        "context_bundle_digest": bundle_digest.to_string(),
        "transcript_tail_digest": tail_digest.to_string(),
        "git_oid": "d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2",
        "native_session_id": "sess-r2-gc-01",
        "source_event_id": "evt-r2-gc-01",
        "idempotency_key": "idem-r2-gc-01",
        "reason": "turn_end",
        "summary": "pr399 r2 checkpoint gc pin regression",
        "delta_bytes": ws_len,
    });
    let ckpt = pg
        .node_gw_checkpoint(&node_id, &boot_id, job_id, epoch, &checkpoint, |v| {
            v["ok"] == true
        })
        .expect("checkpoint call");
    assert!(ckpt.committed, "checkpoint must commit: {}", ckpt.answer);
    assert_eq!(ckpt.answer["dedup"], false);

    // --- The ledger advertises exactly the pinning roots -------------------
    let pg_roots = pg
        .list_remote_checkpoint_gc_roots()
        .expect("checkpoint gc roots");
    for digest in [
        &snap_digest,
        &ws_tree,
        &parent_snap_digest,
        &bundle_digest,
        &tail_digest,
    ] {
        assert!(
            pg_roots.contains(&digest.to_string()),
            "checkpoint root {digest} must be advertised by SQL: {pg_roots:?}"
        );
    }
    let extra_roots = ledger.list_extra_gc_roots().expect("RefLedger extra roots");
    assert!(
        extra_roots.contains(&bundle_digest) && extra_roots.contains(&tail_digest),
        "the trait adapter must surface bundle/tail extra roots: {extra_roots:?}"
    );
    let all_refs = ledger.list_refs(None).expect("all ledger refs");
    assert!(
        all_refs.iter().any(|r| {
            r.name == format!("remote-ckpt/{job_id}")
                && r.kind == D6RefKind::Wip
                && r.snapshot == snap_digest
        }),
        "the remote-ckpt wip ref must pin the checkpoint snapshot: {all_refs:?}"
    );

    // --- Two persistent GC sweeps with zero grace --------------------------
    let seq_now = pg.latest_ref_log_seq().expect("ref log seq");
    let gc1 =
        run_persistent_gc_for_ledger(&cas, ledger.as_ref(), &binding, seq_now, Duration::ZERO)
            .expect("gc sweep 1");
    // One ref root (remote-ckpt/<job>) plus five checkpoint digest columns.
    assert_eq!(gc1.roots, 6, "sweep 1 root count: {gc1:?}");
    assert!(
        gc1.deleted_objects.is_empty(),
        "round 1 must only mark the decoy unreachable: {:?}",
        gc1.deleted_objects
    );
    assert!(
        cas.cas().has(&decoy_digest),
        "the decoy survives round 1 behind the two-consecutive-round gate"
    );

    let gc2 =
        run_persistent_gc_for_ledger(&cas, ledger.as_ref(), &binding, seq_now, Duration::ZERO)
            .expect("gc sweep 2");
    assert_eq!(gc2.roots, 6, "sweep 2 root count: {gc2:?}");
    assert!(
        gc2.deleted_objects.contains(&decoy_digest),
        "the unreferenced decoy is collected on round 2: {:?}",
        gc2.deleted_objects
    );
    assert!(
        !cas.cas().has(&decoy_digest),
        "the decoy object file must be removed after sweep 2"
    );

    // --- The whole checkpoint recovery graph survives and reconstructs -----
    for digest in [
        &snap_digest,
        &ws_tree,
        &parent_snap_digest,
        &parent_tree,
        &state_id,
        &parent_state_id,
        &tail_digest,
    ] {
        assert!(
            cas.cas().has(digest),
            "checkpoint object {digest} must survive both GC sweeps"
        );
    }
    assert!(
        cas.cas()
            .verify_stored_chunk_index(&ws_file_id)
            .is_ok_and(|size| size == ws_len),
        "the chunked workspace index must verify after GC"
    );
    assert_eq!(
        cas.cas()
            .read_blob(&ws_file_id)
            .expect("reconstruct workspace file"),
        ws_payload,
        "the chunked workspace file must reconstruct byte-for-byte"
    );
    assert!(
        cas.cas()
            .verify_stored_chunk_index(&bundle_digest)
            .is_ok_and(|size| size == bundle_len),
        "the chunked context-bundle index must verify after GC (extra-root path)"
    );
    assert_eq!(
        cas.cas()
            .read_blob(&bundle_digest)
            .expect("reconstruct context bundle"),
        bundle_payload,
        "the chunked context bundle must reconstruct byte-for-byte"
    );
    assert_eq!(
        cas.cas()
            .read_blob(&tail_digest)
            .expect("read transcript tail"),
        tail_bytes,
        "the plain transcript tail must survive via its extra root"
    );
    for chunk in cas
        .cas()
        .read_chunk_index(&ws_file_id)
        .expect("workspace chunk index")
        .chunks
    {
        assert!(
            cas.cas().has(&chunk.id),
            "workspace chunk {} must survive GC",
            chunk.id
        );
    }
    for chunk in cas
        .cas()
        .read_chunk_index(&bundle_digest)
        .expect("bundle chunk index")
        .chunks
    {
        assert!(
            cas.cas().has(&chunk.id),
            "bundle chunk {} must survive GC",
            chunk.id
        );
    }
    assert!(cas.cas().chunk_index_path(&ws_file_id).is_file());
    assert!(cas.cas().chunk_index_path(&bundle_digest).is_file());

    // GC only touches the CAS: the PG pinning records still advertise all five
    // roots for any later sweep / recovery.
    assert_eq!(
        pg.list_remote_checkpoint_gc_roots()
            .expect("checkpoint roots after GC")
            .len(),
        5
    );
}

/// Mirrors the gateway's `checkpoint_journal_entry` (spawn-node-gateway
/// `cas_sync.rs`): project the R3 checkpoint answer's `ref_seq /
/// ref_project / ref_name / old_snapshot / git_oid` fields into the CAS
/// `refs.journal` record so PG `spawn_ref_log.seq` and the journal stay
/// aligned. The host test performs the append itself because it drives the
/// PG ledger directly (the gateway E2E suite covers the in-process wiring).
fn r3_journal_entry_from_checkpoint_answer(
    answer: &serde_json::Value,
    new_snapshot: &Digest,
    at_ms: i64,
) -> Result<JournalEntry, String> {
    let seq = answer["ref_seq"]
        .as_i64()
        .ok_or_else(|| "answer missing integer ref_seq".to_owned())?;
    let seq = u64::try_from(seq).map_err(|_| "ref_seq negative".to_owned())?;
    if seq == 0 {
        return Err("ref_seq must be >= 1".to_owned());
    }
    let project = answer["ref_project"]
        .as_str()
        .ok_or_else(|| "answer missing ref_project".to_owned())?
        .to_owned();
    let name = answer["ref_name"]
        .as_str()
        .ok_or_else(|| "answer missing ref_name".to_owned())?
        .to_owned();
    let old_snapshot = match answer["old_snapshot"].as_str() {
        Some(raw) if !raw.is_empty() => {
            Some(Digest::parse(raw).map_err(|error| format!("old_snapshot parse: {error}"))?)
        }
        _ => None,
    };
    let git_oid_raw = answer["git_oid"]
        .as_str()
        .ok_or_else(|| "answer missing git_oid".to_owned())?;
    let git_oid =
        GitOid::parse_hex(git_oid_raw).map_err(|error| format!("git_oid parse: {error}"))?;
    Ok(JournalEntry {
        seq,
        project,
        name,
        kind: "wip".to_owned(),
        old_snapshot,
        new_snapshot: new_snapshot.clone(),
        git_oid,
        at_ms,
    })
}

/// PR#399 R3 F2 (mandated host regression): Turn 1 publishes a NESTED
/// workspace subtree (two levels of directory entries) containing a >4 MiB
/// chunked file plus a chunked context-bundle column and a plain tail. Turn 2
/// advances `remote-ckpt/<job>` `wip` to `snap_2` whose `parents` is EMPTY —
/// `snap_1` is deliberately unlinked. The Turn 1 graph is pinned only by the
/// Turn 1 checkpoint row's typed digest columns (snapshot → snapshot queue,
/// tree → tree queue, bundle/tail → blob roots with chunk expansion). Two
/// real persistent GC sweeps (zero grace, two-round decoy gate) must keep the
/// entire Turn 1 nested subtree, indexes and chunks byte-exact, while an
/// unreferenced decoy is marked on sweep 1 and collected on sweep 2. Each
/// committed checkpoint also appends the matching `refs.journal` entry under
/// `refs.journal.lock`, with seq parity against `spawn_ref_log`.
#[test]
#[expect(clippy::too_many_lines)]
fn pr399_r3_two_turn_unlinked_snap_survives_two_gc_sweeps() {
    let scratch = Scratch::new("pr399_r3_two_turn");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("r3_two_turn_unlinked"));
    let binding = binding_from_pg(&ledger.pg);
    bind_store_gc_fence(&cas, &binding).expect("bind gc fence");
    let pg = &ledger.pg;

    // --- Turn 1: nested workspace subtree with a chunked large file --------
    let state1_bytes = b"{\"phase\":\"turn_end\",\"turn_seq\":1}\n".to_vec();
    let (state1_id, state1_sz) = cas.put_bytes_blob(&state1_bytes).expect("state1 blob");
    let main_rs = b"fn main() { /* turn 1 nested src */ }\n".to_vec();
    let (main_id, main_sz) = cas.put_bytes_blob(&main_rs).expect("main.rs blob");
    let nested_txt = b"deep nested turn-1 artifact content\n".to_vec();
    let (nested_id, nested_sz) = cas.put_bytes_blob(&nested_txt).expect("nested blob");

    let ws1_payload = r2_checkpoint_payload(31, 7, 4_718_592);
    let (ws1_id, ws1_len) = cas
        .put_bytes_blob(&ws1_payload)
        .expect("chunked turn1 workspace file");
    assert!(
        cas.cas().chunk_index_path(&ws1_id).is_file(),
        "the 4.7 MiB turn1 workspace file must be chunked"
    );

    let deep_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"nested.txt".to_vec(),
                &nested_id,
                nested_sz,
            )])
            .expect("deep tree"),
        )
        .expect("put deep tree");
    let src_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file(b"main.rs".to_vec(), &main_id, main_sz),
                TreeEntry::dir(b"deep".to_vec(), &deep_tree),
            ])
            .expect("src tree"),
        )
        .expect("put src tree");
    let assets_tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"workspace-large.bin".to_vec(),
                &ws1_id,
                ws1_len,
            )])
            .expect("assets tree"),
        )
        .expect("put assets tree");
    let root1 = cas
        .put_tree_cached(
            &Tree::from_entries(vec![
                TreeEntry::file(b"state.json".to_vec(), &state1_id, state1_sz),
                TreeEntry::dir(b"src".to_vec(), &src_tree),
                TreeEntry::dir(b"assets".to_vec(), &assets_tree),
            ])
            .expect("turn1 root tree"),
        )
        .expect("put turn1 root tree");

    let snap1 = Snapshot {
        tree: root1.clone(),
        parents: Vec::new(),
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000300 +0000",
            "Spawn <spawn@localhost> 1700000300 +0000",
            "r3 two-turn checkpoint turn 1\n",
        ),
    };
    let snap1_digest = cas
        .cas()
        .put_merkle_snapshot(&snap1)
        .expect("put turn1 snapshot");
    cas.cas().sync_store().expect("sync turn1 graph");

    // Turn 1 recovery columns: a chunked context bundle (standalone blob
    // root with index/chunk expansion) and a plain transcript tail.
    let bundle1_payload = r2_checkpoint_payload(17, 11, 5_000_000);
    let (bundle1_id, bundle1_len) = cas
        .put_bytes_blob(&bundle1_payload)
        .expect("chunked turn1 context bundle");
    assert!(
        cas.cas().chunk_index_path(&bundle1_id).is_file(),
        "the 5 MiB turn1 bundle must be chunked"
    );
    let tail1_bytes = b"transcript tail: turn 1 ...\n".to_vec();
    let (tail1_id, tail1_len) = cas.put_bytes_blob(&tail1_bytes).expect("tail1 blob");
    assert_eq!(tail1_len, u64::try_from(tail1_bytes.len()).unwrap());

    // --- Turn 2: a small new snapshot that does NOT parent snap_1 ----------
    let turn2_bytes = b"turn 2 workspace: snap_2 deliberately has no snap_1 parent\n".to_vec();
    let (turn2_id, turn2_sz) = cas.put_bytes_blob(&turn2_bytes).expect("turn2 file blob");
    let root2 = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"turn2.txt".to_vec(),
                &turn2_id,
                turn2_sz,
            )])
            .expect("turn2 tree"),
        )
        .expect("put turn2 tree");
    let snap2 = Snapshot {
        tree: root2.clone(),
        parents: Vec::new(),
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000400 +0000",
            "Spawn <spawn@localhost> 1700000400 +0000",
            "r3 two-turn checkpoint turn 2 (unlinked from turn 1)\n",
        ),
    };
    let snap2_digest = cas
        .cas()
        .put_merkle_snapshot(&snap2)
        .expect("put turn2 snapshot");
    let tail2_bytes = b"transcript tail: turn 2 ...\n".to_vec();
    let (tail2_id, _tail2_len) = cas.put_bytes_blob(&tail2_bytes).expect("tail2 blob");

    // Unreferenced decoy the two sweeps must collect on round 2.
    let decoy_bytes = b"decoy-unreferenced-pr399-r3-two-turn\n".to_vec();
    let (decoy_digest, _decoy_len) = cas.put_bytes_blob(&decoy_bytes).expect("decoy blob");

    // --- Real PG enrollment + job grant (same harness as the R2 template) --
    let node_name = "n_r3_two_turn";
    let boot_id = format!("{:016x}a399000000000002", 2_u64);
    let spec_sha = "c".repeat(64);
    let token = [91_u8; 32];
    let pubkey = [92_u8; 32];
    pg.node_enroll_token(node_name, None, &token, 600_000)
        .expect("enroll token");
    let enrolled = pg
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot_id,
                spec_sha256: &spec_sha,
                spec: &json!({"v": 1, "name": node_name, "holds": {}}),
            },
            |answer| answer["ok"] == true,
        )
        .expect("node enroll");
    assert!(
        enrolled.committed,
        "enroll must commit: {}",
        enrolled.answer
    );
    let node_id = enrolled.answer["node_id"]
        .as_str()
        .expect("node id")
        .to_string();

    let warm_beat = json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": {"gate_sandbox": {"free": 0, "total": 0}},
        "tmpfs_budget_mb": {"free": 0, "total": 0},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
    });
    pg.node_gw_beat(&node_id, &boot_id, 1, &warm_beat, |_| true)
        .expect("warm beat");

    let job_id = "job-r3-two-turn-01";
    pg.remote_job_enqueue(&RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"inputs": {}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::new(),
        base_commit: None,
        max_attempts: Some(1),
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    })
    .expect("enqueue two-turn job");

    let grant_beat = json!({
        "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
        "capacities": {"gate_sandbox": {"free": 1, "total": 1}},
        "tmpfs_budget_mb": {"free": 1000, "total": 1000},
        "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
    });
    let grant = pg
        .node_gw_beat(&node_id, &boot_id, 2, &grant_beat, |_| true)
        .expect("grant beat");
    let epoch = grant.answer["grants"]
        .as_array()
        .expect("grants array")
        .iter()
        .find(|g| g["job_id"].as_str() == Some(job_id))
        .map(|g| g["lease_epoch"].as_i64().expect("lease epoch"))
        .expect("two-turn job granted");
    assert_eq!(epoch, 1, "first grant advances the row from epoch 0 to 1");

    // --- Turn 1 checkpoint commit + matching refs.journal append -----------
    let ckpt1_body = json!({
        "turn_seq": 1,
        "snapshot_digest": snap1_digest.to_string(),
        "tree_digest": root1.to_string(),
        "context_bundle_digest": bundle1_id.to_string(),
        "transcript_tail_digest": tail1_id.to_string(),
        "git_oid": "e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3e3",
        "native_session_id": "sess-r3-two-01",
        "source_event_id": "evt-r3-two-1",
        "idempotency_key": "idem-r3-two-turn-1",
        "reason": "turn_end",
        "summary": "pr399 r3 two-turn unlinked snap regression turn 1",
        "delta_bytes": ws1_len,
    });
    let jlock1 = cas.cas().lock_refs_journal().expect("refs journal lock 1");
    let ck1 = pg
        .node_gw_checkpoint(&node_id, &boot_id, job_id, epoch, &ckpt1_body, |v| {
            v["ok"] == true
        })
        .expect("turn1 checkpoint");
    assert!(
        ck1.committed,
        "turn1 checkpoint must commit: {}",
        ck1.answer
    );
    assert_eq!(ck1.answer["dedup"], false);
    assert!(
        ck1.answer["ref_seq"].as_i64().is_some(),
        "R3 schema must return ref_seq: {}",
        ck1.answer
    );
    assert_eq!(ck1.answer["ref_project"], "_remote_checkpoints");
    assert_eq!(ck1.answer["ref_name"], format!("remote-ckpt/{job_id}"));
    assert!(
        ck1.answer["old_snapshot"].is_null(),
        "first ref has no old snapshot"
    );
    let entry1 = r3_journal_entry_from_checkpoint_answer(
        &ck1.answer,
        &snap1_digest,
        ck1.answer["recorded_at_ms"].as_i64().unwrap_or(0),
    )
    .expect("journal entry 1");
    cas.cas()
        .append_ref_journal(&entry1)
        .expect("append refs.journal entry 1");
    drop(jlock1);

    // --- Turn 2 checkpoint: same ref advances to the unlinked snap_2 -------
    let ckpt2_body = json!({
        "turn_seq": 2,
        "snapshot_digest": snap2_digest.to_string(),
        "tree_digest": root2.to_string(),
        "transcript_tail_digest": tail2_id.to_string(),
        "git_oid": "e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4",
        "native_session_id": "sess-r3-two-02",
        "source_event_id": "evt-r3-two-2",
        "idempotency_key": "idem-r3-two-turn-2",
        "reason": "turn_end",
        "summary": "pr399 r3 two-turn unlinked snap regression turn 2",
        "delta_bytes": turn2_sz,
    });
    let jlock2 = cas.cas().lock_refs_journal().expect("refs journal lock 2");
    let ck2 = pg
        .node_gw_checkpoint(&node_id, &boot_id, job_id, epoch, &ckpt2_body, |v| {
            v["ok"] == true
        })
        .expect("turn2 checkpoint");
    assert!(
        ck2.committed,
        "turn2 checkpoint must commit: {}",
        ck2.answer
    );
    assert_eq!(ck2.answer["dedup"], false);
    // The PG ref-log records the exact snap1 -> snap2 transition even though
    // snap_2's snapshot parents list is empty.
    assert_eq!(
        ck2.answer["old_snapshot"].as_str(),
        Some(snap1_digest.to_string().as_str()),
        "turn2 old_snapshot must be turn1's snap"
    );
    let entry2 = r3_journal_entry_from_checkpoint_answer(
        &ck2.answer,
        &snap2_digest,
        ck2.answer["recorded_at_ms"].as_i64().unwrap_or(0),
    )
    .expect("journal entry 2");
    cas.cas()
        .append_ref_journal(&entry2)
        .expect("append refs.journal entry 2");
    drop(jlock2);

    // --- refs.journal mirrors spawn_ref_log exactly ------------------------
    let journal = cas.cas().read_ref_journal().expect("read refs.journal");
    assert_eq!(
        journal.len(),
        2,
        "one journal line per committed checkpoint"
    );
    assert_eq!(journal[0], entry1);
    assert_eq!(journal[1], entry2);
    assert_eq!(
        entry1.seq,
        u64::try_from(ck1.answer["ref_seq"].as_i64().unwrap()).unwrap()
    );
    assert_eq!(
        entry2.seq,
        u64::try_from(ck2.answer["ref_seq"].as_i64().unwrap()).unwrap()
    );
    assert_eq!(entry1.old_snapshot, None);
    assert_eq!(entry2.old_snapshot, Some(snap1_digest.clone()));
    assert_eq!(entry2.new_snapshot, snap2_digest);
    assert_eq!(entry2.kind, "wip");
    assert_eq!(entry2.project, "_remote_checkpoints");
    assert_eq!(entry2.name, format!("remote-ckpt/{job_id}"));
    let pg_seq = pg.latest_ref_log_seq().expect("pg ref log seq");
    assert_eq!(
        pg_seq, entry2.seq,
        "PG ref_log seq and CAS journal seq must align"
    );
    assert_eq!(cas.cas().latest_seq().expect("journal latest seq"), pg_seq);

    // --- Typed GC roots classify both turns' columns -----------------------
    let typed = ledger
        .list_extra_gc_roots_typed()
        .expect("typed checkpoint gc roots");
    assert_eq!(typed.snapshots.len(), 2, "snap1 + snap2 columns: {typed:?}");
    assert!(typed.snapshots.contains(&snap1_digest));
    assert!(typed.snapshots.contains(&snap2_digest));
    assert_eq!(typed.trees.len(), 2, "root1 + root2 columns: {typed:?}");
    assert!(typed.trees.contains(&root1));
    assert!(typed.trees.contains(&root2));
    assert_eq!(typed.blobs.len(), 3, "bundle1 + tail1 + tail2: {typed:?}");
    assert!(typed.blobs.contains(&bundle1_id));
    assert!(typed.blobs.contains(&tail1_id));
    assert!(typed.blobs.contains(&tail2_id));

    let all_refs = ledger.list_refs(None).expect("all ledger refs");
    assert!(
        all_refs.iter().any(|r| {
            r.name == format!("remote-ckpt/{job_id}")
                && r.kind == D6RefKind::Wip
                && r.snapshot == snap2_digest
        }),
        "the wip ref must now pin snap_2 (unlinked from snap_1): {all_refs:?}"
    );

    // --- Two persistent GC sweeps with zero grace --------------------------
    let seq_now = pg.latest_ref_log_seq().expect("ref log seq before gc");
    let gc1 =
        run_persistent_gc_for_ledger(&cas, ledger.as_ref(), &binding, seq_now, Duration::ZERO)
            .expect("gc sweep 1");
    // 1 ref root (snap_2) + 7 typed columns across the two rows
    // (turn1: snap/tree/bundle/tail = 4; turn2: snap/tree/tail = 3).
    assert_eq!(gc1.roots, 8, "sweep 1 root count: {gc1:?}");
    assert!(
        gc1.deleted_objects.is_empty(),
        "round 1 must only mark the decoy unreachable: {:?}",
        gc1.deleted_objects
    );
    assert!(
        cas.cas().has(&decoy_digest),
        "the decoy survives round 1 behind the two-consecutive-round gate"
    );

    let gc2 =
        run_persistent_gc_for_ledger(&cas, ledger.as_ref(), &binding, seq_now, Duration::ZERO)
            .expect("gc sweep 2");
    assert_eq!(gc2.roots, 8, "sweep 2 root count: {gc2:?}");
    assert!(
        gc2.deleted_objects.contains(&decoy_digest),
        "the unreferenced decoy is collected on round 2: {:?}",
        gc2.deleted_objects
    );
    assert!(
        !cas.cas().has(&decoy_digest),
        "decoy object removed after sweep 2"
    );

    // --- Turn 1's ENTIRE unlinked subtree survives and reconstructs --------
    // Chunked file digests have no plain `objects/` file (their bytes live in
    // chunks plus a `chunk-index/` record), so they are checked with
    // `has_blob`; every tree/snapshot/small-blob digest is a plain object.
    eprintln!("R3 GC sweep1 deleted: {:?}", gc1.deleted_objects);
    eprintln!("R3 GC sweep2 deleted: {:?}", gc2.deleted_objects);
    let tracked_plain: [(&str, &Digest); 13] = [
        ("snap1", &snap1_digest),
        ("root1", &root1),
        ("src_tree", &src_tree),
        ("deep_tree", &deep_tree),
        ("assets_tree", &assets_tree),
        ("state1", &state1_id),
        ("main", &main_id),
        ("nested", &nested_id),
        ("tail1", &tail1_id),
        ("snap2", &snap2_digest),
        ("root2", &root2),
        ("turn2", &turn2_id),
        ("tail2", &tail2_id),
    ];
    for (name, digest) in tracked_plain {
        assert!(
            cas.cas().has(digest),
            "R3 two-turn plain object {name} {digest} must survive both GC sweeps"
        );
    }
    for (name, digest) in [
        ("ws1_chunked_file", &ws1_id),
        ("bundle1_chunked", &bundle1_id),
    ] {
        assert!(
            cas.cas().has_blob(digest),
            "R3 two-turn chunked root {name} {digest} (index or object) must survive"
        );
        assert!(
            cas.cas().chunk_index_path(digest).is_file(),
            "R3 two-turn chunked root {name} {digest} must keep its chunk index"
        );
    }

    // The nested chunked workspace file: index verifies and bytes are exact.
    assert!(
        cas.cas()
            .verify_stored_chunk_index(&ws1_id)
            .is_ok_and(|size| size == ws1_len),
        "turn1 chunked workspace index must verify after GC"
    );
    assert_eq!(
        cas.cas()
            .read_blob(&ws1_id)
            .expect("reconstruct turn1 workspace file"),
        ws1_payload,
        "Turn 1 nested chunked file must reconstruct byte-for-byte despite snap_2 unlinking snap_1"
    );
    for chunk in cas
        .cas()
        .read_chunk_index(&ws1_id)
        .expect("ws1 chunk index")
        .chunks
    {
        assert!(
            cas.cas().has(&chunk.id),
            "ws1 chunk {} must survive GC",
            chunk.id
        );
    }

    // Turn 1's chunked bundle column expands through the typed blob root.
    assert!(
        cas.cas()
            .verify_stored_chunk_index(&bundle1_id)
            .is_ok_and(|size| size == bundle1_len),
        "turn1 chunked bundle index must verify after GC (typed blob root)"
    );
    assert_eq!(
        cas.cas()
            .read_blob(&bundle1_id)
            .expect("reconstruct turn1 bundle"),
        bundle1_payload,
        "Turn 1 chunked bundle must reconstruct byte-for-byte"
    );
    for chunk in cas
        .cas()
        .read_chunk_index(&bundle1_id)
        .expect("bundle1 chunk index")
        .chunks
    {
        assert!(
            cas.cas().has(&chunk.id),
            "bundle1 chunk {} must survive GC",
            chunk.id
        );
    }
    assert_eq!(
        cas.cas().read_blob(&tail1_id).expect("read tail1"),
        tail1_bytes,
        "Turn 1 plain tail column must survive via its typed blob root"
    );
    assert_eq!(
        cas.cas().read_blob(&turn2_id).expect("read turn2 file"),
        turn2_bytes,
        "Turn 2 workspace file must survive"
    );

    // PG still advertises all seven non-null checkpoint columns for recovery.
    assert_eq!(
        pg.list_remote_checkpoint_gc_roots()
            .expect("checkpoint roots after GC")
            .len(),
        7
    );
}

/// PR#399 R5 P1-3 DR acceptance (mandated host regression): the real
/// `spawn_node_gw_checkpoint` transaction persists the gateway-projected
/// canonical 40-hex Git OID carried in the checkpoint payload (the R5 SQL arm
/// validates `^[0-9a-f]{40}$`, stores it on `spawn_snapshots`, re-selects it
/// after the upsert and returns it), and the matching `refs.journal` entry
/// records that exact OID.
///
/// A PostgreSQL ledger loss is then recovered by `reconcile_refs_journal`.
/// The D6 ledger tables are deliberately immutable: `spawn_snapshots` has a
/// BEFORE DELETE trigger that always raises `42501` and `spawn_ref_log` is
/// append-only, so a real backup-restore/DR event presents an EMPTY migrated
/// ledger schema rather than rows removed through the guarded API. The test
/// therefore opens a second isolated (empty) schema as the restored PG ledger
/// while the CAS root and its `refs.journal` survive untouched. Reconcile must
/// re-project the canonical OID from the surviving CAS commit object,
/// re-record the snapshot with that same OID (zero `OidMismatch`), and replay
/// the `remote-ckpt/<job>` wip ref to the checkpoint snapshot. The restored
/// row's git_oid equals the canonical projection — never the historical
/// `substr(snapshot_digest, 8, 40)` sha256-prefix default.
#[test]
#[expect(clippy::too_many_lines)]
fn pr399_r5_canonical_git_oid_dr_replay_restores_remote_ckpt() {
    let scratch = Scratch::new("pr399_r5_dr_oid");
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger = Arc::new(PgRefLedger::connect_isolated("r5_dr_primary"));
    let pg = &ledger.pg;

    // One parentless V1 checkpoint snapshot: a single blob/tree plus a fixed
    // commit body, so the canonical SHA-1 commit OID is deterministic and does
    // not depend on parent-OID resolution.
    let file_bytes = b"pr399-r5-dr canonical git oid payload\n".to_vec();
    let (file_id, file_len) = cas.put_bytes_blob(&file_bytes).expect("dr file blob");
    let tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"dr.txt".to_vec(),
                &file_id,
                file_len,
            )])
            .expect("dr tree"),
        )
        .expect("put dr tree");
    let snap = Snapshot {
        tree: tree.clone(),
        parents: Vec::new(),
        commit_body: format_commit_body(
            "Spawn <spawn@localhost> 1700000500 +0000",
            "Spawn <spawn@localhost> 1700000500 +0000",
            "pr399 r5 canonical git oid DR checkpoint\n",
        ),
    };
    let snap_digest = cas
        .cas()
        .put_merkle_snapshot(&snap)
        .expect("put dr snapshot");
    cas.cas().sync_store().expect("sync dr graph");

    // The canonical OID projected through the SAME CasMerkleStore path the
    // gateway's resolver and the reconciler use (V1 snapshot, no parents).
    let commit = cas
        .cas()
        .get_commit_object(&snap_digest)
        .expect("read dr commit object");
    let canonical_oid = cas
        .project_commit_object_oid(&commit, &[])
        .expect("project canonical dr git oid");
    let canonical_hex = canonical_oid.to_hex();
    // The SQL historical default is `substr(v_snapshot, 8, 40)` (1-indexed):
    // the `sha256:` prefix is 7 chars, so in Rust byte indices that is [7..47].
    let snap_str = snap_digest.to_string();
    assert!(
        snap_str.starts_with("sha256:"),
        "digest carries the sha256: prefix"
    );
    let fallback_hex = &snap_str[7..47];
    assert_eq!(fallback_hex.len(), 40);
    assert_ne!(
        canonical_hex, fallback_hex,
        "the projected SHA-1 must differ from the sha256-hex-prefix default"
    );

    // --- Real PG enrollment + job grant (same sequence as the R2/R3 template) --
    let node_name = "n_r5_dr_oid";
    let boot_id = format!("{:016x}a599000000000005", 5_u64);
    let spec_sha = "d".repeat(64);
    let token = [93_u8; 32];
    let pubkey = [94_u8; 32];
    pg.node_enroll_token(node_name, None, &token, 600_000)
        .expect("enroll token");
    let enrolled = pg
        .node_gw_enroll(
            &NodeEnroll {
                token_sha256: &token,
                pubkey: &pubkey,
                boot_id: &boot_id,
                spec_sha256: &spec_sha,
                spec: &json!({"v": 1, "name": node_name, "holds": {}}),
            },
            |answer| answer["ok"] == true,
        )
        .expect("node enroll");
    assert!(
        enrolled.committed,
        "enroll must commit: {}",
        enrolled.answer
    );
    let node_id = enrolled.answer["node_id"]
        .as_str()
        .expect("node id")
        .to_string();

    pg.node_gw_beat(
        &node_id,
        &boot_id,
        1,
        &json!({
            "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
            "capacities": {"gate_sandbox": {"free": 0, "total": 0}},
            "tmpfs_budget_mb": {"free": 0, "total": 0},
            "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
        }),
        |_| true,
    )
    .expect("warm beat");

    let job_id = "job-r5-dr-oid-01";
    pg.remote_job_enqueue(&RemoteJobSpec {
        job_id: job_id.to_string(),
        kind: RemoteJobKind::Gate,
        cell_id: None,
        priority: None,
        judging_id: None,
        mission_id: None,
        task_id: None,
        spec: json!({"inputs": {}}),
        requires: BTreeMap::new(),
        cost: BTreeMap::new(),
        base_commit: None,
        max_attempts: Some(1),
        queue_wait_ms: None,
        attended_on: None,
        required_labels: Vec::new(),
    })
    .expect("enqueue dr job");

    let grant = pg
        .node_gw_beat(
            &node_id,
            &boot_id,
            2,
            &json!({
                "v": 1, "cell_id": "c0", "state": "idle", "spec_sha256": spec_sha,
                "capacities": {"gate_sandbox": {"free": 1, "total": 1}},
                "tmpfs_budget_mb": {"free": 1000, "total": 1000},
                "leases": [], "lease_results_pending": [], "warm_bases": [], "edge": "timer"
            }),
            |_| true,
        )
        .expect("grant beat");
    let epoch = grant.answer["grants"]
        .as_array()
        .expect("grants array")
        .iter()
        .find(|g| g["job_id"].as_str() == Some(job_id))
        .map(|g| g["lease_epoch"].as_i64().expect("lease epoch"))
        .expect("dr job granted");
    assert_eq!(epoch, 1, "first grant advances the job epoch to 1");

    // --- Checkpoint carrying the canonical projected git_oid + journal append --
    let ckpt_body = json!({
        "turn_seq": 1,
        "snapshot_digest": snap_digest.to_string(),
        "tree_digest": tree.to_string(),
        "git_oid": canonical_hex,
        "native_session_id": "sess-r5-dr-01",
        "source_event_id": "evt-r5-dr-1",
        "idempotency_key": "idem-r5-dr-1",
        "reason": "turn_end",
        "summary": "pr399 r5 canonical git oid DR checkpoint",
        "delta_bytes": file_len,
    });
    let jlock = cas.cas().lock_refs_journal().expect("refs journal lock");
    let ck = pg
        .node_gw_checkpoint(&node_id, &boot_id, job_id, epoch, &ckpt_body, |v| {
            v["ok"] == true
        })
        .expect("r5 dr checkpoint");
    assert!(ck.committed, "checkpoint must commit: {}", ck.answer);
    assert_eq!(ck.answer["dedup"], false);
    assert_eq!(
        ck.answer["git_oid"].as_str(),
        Some(canonical_hex.as_str()),
        "SQL must persist and return the canonical projected git_oid, \
         not the sha256-prefix fallback: {}",
        ck.answer
    );
    assert_eq!(ck.answer["ref_project"], "_remote_checkpoints");
    assert_eq!(ck.answer["ref_name"], format!("remote-ckpt/{job_id}"));
    let entry = r3_journal_entry_from_checkpoint_answer(
        &ck.answer,
        &snap_digest,
        ck.answer["recorded_at_ms"].as_i64().unwrap_or(0),
    )
    .expect("dr journal entry");
    assert_eq!(entry.git_oid.to_hex(), canonical_hex);
    cas.cas()
        .append_ref_journal(&entry)
        .expect("append dr journal entry");
    drop(jlock);

    // Pre-loss ledger already records the canonical OID and the remote ref.
    let before = ledger
        .get_snapshot(&snap_digest)
        .expect("get snapshot pre-loss")
        .expect("checkpoint snapshot row present");
    assert_eq!(before.git_oid.to_hex(), canonical_hex);
    let refs_before = ledger.list_refs(None).expect("list refs pre-loss");
    assert!(
        refs_before.iter().any(|r| {
            r.project == "_remote_checkpoints"
                && r.name == format!("remote-ckpt/{job_id}")
                && r.kind == D6RefKind::Wip
                && r.snapshot == snap_digest
        }),
        "remote-ckpt ref present before DR: {refs_before:?}"
    );
    assert_eq!(
        pg.latest_ref_log_seq().expect("ref log seq"),
        entry.seq,
        "the primary schema's ref_log seq aligns with the journal entry"
    );

    // --- PostgreSQL ledger loss: a fresh empty migrated schema is the DR
    // restore state (the guarded immutable tables cannot be DELETE'd). The CAS
    // root and refs.journal are outside PG and survive. -----------------------
    let restored = PgRefLedger::connect_isolated("r5_dr_restore");
    assert!(
        restored
            .list_refs(None)
            .expect("empty restored refs")
            .is_empty(),
        "the restored ledger starts with no refs"
    );
    assert!(
        restored
            .get_snapshot(&snap_digest)
            .expect("restored snapshot lookup")
            .is_none(),
        "the restored ledger has no snapshot rows"
    );

    // --- Reconcile replays the surviving journal into the empty ledger ------
    let report = match reconcile_refs_journal(&cas, &restored, 0, "pr399-r5-dr-restore") {
        Ok(report) => report,
        Err(D6StoreError::OidMismatch {
            expected, actual, ..
        }) => panic!(
            "canonical git_oid must replay with zero OidMismatch: journal={expected} ledger={actual}"
        ),
        Err(other) => panic!("reconcile after DR failed: {other}"),
    };
    assert_eq!(report.entries_considered, 1, "{report:?}");
    assert_eq!(report.entries_replayed, 1, "{report:?}");
    assert_eq!(report.already_applied, 0, "{report:?}");
    assert_eq!(report.last_journal_seq, entry.seq);
    assert!(report.last_ledger_seq >= entry.seq, "{report:?}");

    // The remote-ckpt/<job> wip ref is restored to the exact checkpoint snap.
    let refs_after = restored.list_refs(None).expect("list refs after reconcile");
    assert!(
        refs_after.iter().any(|r| {
            r.project == "_remote_checkpoints"
                && r.name == format!("remote-ckpt/{job_id}")
                && r.kind == D6RefKind::Wip
                && r.snapshot == snap_digest
        }),
        "remote-ckpt/<job> must be restored to the checkpoint snapshot: {refs_after:?}"
    );

    // The re-recorded snapshot carries the EQUAL canonical git_oid that the
    // reconciler re-projected from the CAS commit object and matched against
    // the journal entry; it is still not the sha256-prefix fallback.
    let after = restored
        .get_snapshot(&snap_digest)
        .expect("get snapshot post-replay")
        .expect("snapshot re-recorded by reconcile");
    assert_eq!(after.git_oid.to_hex(), canonical_hex);
    assert_eq!(after.git_oid.to_hex(), entry.git_oid.to_hex());
    assert_ne!(after.git_oid.to_hex(), fallback_hex);

    // A second reconcile at the journal's own seq has no suffix: the DR
    // replay is stable and idempotent.
    let again = reconcile_refs_journal(&cas, &restored, entry.seq, "pr399-r5-dr-rerun")
        .expect("second reconcile at current seq is a no-op suffix");
    assert_eq!(again.entries_considered, 0, "{again:?}");
}

/// Build a unique synthetic 40-hex Git OID from a repeated two-hex pair.
fn r2_synthetic_oid(pair: &str) -> GitOid {
    GitOid::parse_hex(&pair.repeat(20)).expect("synthetic git oid")
}

/// Register the two ledger rows and the `merge-branch` ref that define the
/// R2 FIFO-order mixed-store scenario. Only `ancestor` and the merge `desc`
/// receive rows; `p1`/`p2` exist solely as CAS snapshots (with `p2` corrupt
/// or a phantom digest in the two variants).
fn register_r2_fifo_ledger(
    ledger: &spawn_host::InMemoryRefLedger,
    ancestor_id: &Digest,
    desc_id: &Digest,
    tree_id: &Digest,
    p1_id: &Digest,
    p2_id: &Digest,
) {
    let project = "proj-r2-fifo-order";
    ledger
        .record_snapshot(
            ancestor_id,
            &r2_synthetic_oid("11"),
            tree_id,
            &[],
            project,
            1_700_000_200_000,
        )
        .expect("record ancestor row");
    ledger
        .record_snapshot(
            desc_id,
            &r2_synthetic_oid("22"),
            tree_id,
            &[p1_id.clone(), p2_id.clone()],
            project,
            1_700_000_201_000,
        )
        .expect("record desc row");
    ledger
        .cas_ref(
            project,
            "merge-branch",
            D6RefKind::Branch,
            None,
            desc_id,
            "r2 fifo order",
        )
        .expect("record merge-branch ref");
}

/// R2 P1 #3 shared setup for the `is_ancestor` FIFO-order regression:
/// a mixed-store merge whose FIRST parent (`p1`) is a real CAS commit whose
/// own parent is `ancestor`, while the SECOND parent (`p2`) is bad in one of
/// two ways — absent from both CAS and the ledger (`corrupt_later = false`),
/// or present in CAS but with corrupted bytes (`true`). Only the `ancestor`
/// and merge `desc` rows are recorded in the ledger, so the recursive CTE
/// fast path cannot answer and the CAS-first BFS fallback is exercised.
/// The earlier good sibling must prove ancestry before the later bad sibling's
/// error is applied in strict FIFO replay order.
fn r2_fifo_order_case(tag: &str, corrupt_later: bool) {
    let scratch = Scratch::new(&format!("r2-fifo-{tag}"));
    let cas = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open cas"));
    let ledger = Arc::new(spawn_host::InMemoryRefLedger::new());
    let project = "proj-r2-fifo-order";

    let (blob_id, blob_len) = cas.put_bytes_blob(b"r2 fifo order\n").expect("put blob");
    let tree_id = cas
        .apply_mutations(
            &cas.cas().put_empty_tree().expect("empty tree"),
            &[TreeMutation::Upsert {
                path: vec![b"f.txt".to_vec()],
                kind: TreeEntryKind::File,
                id: blob_id.as_bytes(),
                size: blob_len,
            }],
        )
        .expect("build tree");

    let body = |message: &str| {
        format_commit_body(
            "spawn <r2@localhost> 1700000200 +0000",
            "spawn <r2@localhost> 1700000200 +0000",
            message,
        )
    };
    let ancestor_id = cas
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree: tree_id.clone(),
            parents: vec![],
            commit_body: body("r2 ancestor\n"),
        })
        .expect("put ancestor snapshot");
    let p1_id = cas
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree: tree_id.clone(),
            parents: vec![ancestor_id.clone()],
            commit_body: body("r2 earlier good sibling\n"),
        })
        .expect("put p1 snapshot");
    let p2_id = if corrupt_later {
        let id = cas
            .cas()
            .put_merkle_snapshot(&Snapshot {
                tree: tree_id.clone(),
                parents: vec![],
                commit_body: body("r2 later corrupt sibling\n"),
            })
            .expect("put p2 snapshot");
        // Overwrite the envelope at its content-addressed path with bytes
        // that fail the CAS SHA-256 verification / decode: a non-NotFound
        // damage error (the reader removes the damaged file). CAS loose
        // objects are stored read-only, so grant owner write first.
        let object_path = cas.cas().object_path(&id);
        let mut permissions = fs::metadata(&object_path)
            .expect("p2 object metadata")
            .permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&object_path, permissions).expect("chmod p2 object");
        fs::write(&object_path, b"corrupt-not-a-cas-object").expect("corrupt p2 object");
        id
    } else {
        // A digest with no CAS envelope and no ledger row.
        Digest::parse(&format!("sha256:{}", "cd".repeat(32))).expect("phantom p2 digest")
    };
    let desc_id = cas
        .cas()
        .put_merkle_snapshot(&Snapshot {
            tree: tree_id.clone(),
            parents: vec![p1_id.clone(), p2_id.clone()],
            commit_body: body("r2 merge desc\n"),
        })
        .expect("put desc snapshot");

    register_r2_fifo_ledger(&ledger, &ancestor_id, &desc_id, &tree_id, &p1_id, &p2_id);

    let ws = D6Workspace::new(
        project,
        scratch.join("work"),
        cas.clone(),
        ledger.clone(),
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    );
    let reaches = ws
        .branch_reaches("merge-branch", &ancestor_id.to_string())
        .unwrap_or_else(|error| panic!("case {tag}: branch_reaches must not error: {error}"));
    assert!(
        reaches,
        "case {tag}: the earlier sibling p1's parent is the ancestor; the later \
         sibling's missing/corrupt CAS object must not abort the FIFO walk first"
    );
}

/// Q(a) R2 P1 #3: the later merge parent is absent from BOTH CAS and the
/// ledger; the earlier parent's CAS chain still proves `ancestor`.
#[test]
fn r2_is_ancestor_fifo_order_missing_later_sibling() {
    r2_fifo_order_case("missing-both-stores", false);
}

/// Q(b) R2 P1 #3: the later merge parent exists in CAS but its envelope is
/// corrupt; the earlier parent's CAS chain still proves `ancestor`.
#[test]
fn r2_is_ancestor_fifo_order_corrupt_later_sibling() {
    r2_fifo_order_case("corrupt-cas", true);
}
