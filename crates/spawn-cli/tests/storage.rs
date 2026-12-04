//! Blackbox CLI and PostgreSQL/CAS integration tests for `spawn storage` (`reconcile`, `gc`, `verify-bundle`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use spawn_cas::{CAS_MARKER, Digest, GcFenceBinding, GitOid, Tree, TreeEntry};
use spawn_host::{
    BACKEND_MARKER, CasMerkleStore, D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot,
    PublishRequest, RefLedger, WorkspaceBackend, bind_store_gc_fence, claim_root,
    format_commit_body,
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{PostgresStore, RefKind};

const SPAWN_BIN: &str = env!("CARGO_BIN_EXE_spawn");

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "spawn-storage-it-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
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

fn schema_url(schema: &TestSchema) -> String {
    let url = schema.url();
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}options=-csearch_path%3D{}", schema.name())
}

fn run_spawn(args: &[&str], db_url: Option<&str>) -> Output {
    let mut cmd = Command::new(SPAWN_BIN);
    cmd.args(args)
        .env_remove("SPAWN_D6_CAS_DIR")
        .env_remove("SPAWN_WORKSPACE_ROOT")
        .env_remove("SPAWN_WORKSPACE_BACKEND")
        .env_remove("SPAWN_REPO");
    if let Some(url) = db_url {
        cmd.env("SPAWN_DATABASE_URL", url);
    } else {
        cmd.env_remove("SPAWN_DATABASE_URL");
    }
    cmd.output().expect("execute spawn binary")
}

fn run_spawn_json(args: &[&str], db_url: &str) -> Value {
    let out = run_spawn(args, Some(db_url));
    assert!(
        out.status.success(),
        "spawn {:?} failed (code={:?}):\nstdout:\n{}\nstderr:\n{}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from {:?}: {e}\nstdout:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

struct TestPgRefLedger(Arc<PostgresStore>);

impl TestPgRefLedger {
    const fn to_pg_kind(kind: D6RefKind) -> RefKind {
        match kind {
            D6RefKind::Main => RefKind::Main,
            D6RefKind::Branch => RefKind::Branch,
            D6RefKind::Wip => RefKind::Wip,
            D6RefKind::Tag => RefKind::Tag,
        }
    }

    const fn from_pg_kind(kind: RefKind) -> D6RefKind {
        match kind {
            RefKind::Main => D6RefKind::Main,
            RefKind::Branch => D6RefKind::Branch,
            RefKind::Wip => D6RefKind::Wip,
            RefKind::Tag => D6RefKind::Tag,
        }
    }
}

impl RefLedger for TestPgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let p: Vec<String> = parents.iter().map(Digest::to_string).collect();
        let canonical = self
            .0
            .record_snapshot(
                &id.to_string(),
                &git_oid.to_hex(),
                &tree.to_string(),
                &p,
                project,
                created_at_ms,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        Ok(Digest::parse(&canonical)?)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let row = self
            .0
            .get_snapshot(&id.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        row.map(|r| {
            let parents = r
                .parents
                .iter()
                .map(|s| Digest::parse(s))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(LedgerSnapshot {
                id: Digest::parse(&r.id)?,
                git_oid: GitOid::parse_hex(&r.git_oid)?,
                tree: Digest::parse(&r.tree)?,
                parents,
                project: r.project,
                created_at_ms: r.created_at_ms,
            })
        })
        .transpose()
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let row = self
            .0
            .get_snapshot_by_oid(&git_oid.to_hex())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        row.map(|r| {
            let parents = r
                .parents
                .iter()
                .map(|s| Digest::parse(s))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(LedgerSnapshot {
                id: Digest::parse(&r.id)?,
                git_oid: GitOid::parse_hex(&r.git_oid)?,
                tree: Digest::parse(&r.tree)?,
                parents,
                project: r.project,
                created_at_ms: r.created_at_ms,
            })
        })
        .transpose()
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<std::collections::HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let ids: Vec<String> = ids.iter().map(Digest::to_string).collect();
        self.0
            .snapshots_by_ids(&ids)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|r| {
                let parents = r
                    .parents
                    .iter()
                    .map(|s| Digest::parse(s))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((
                    Digest::parse(&r.id)?,
                    LedgerSnapshot {
                        id: Digest::parse(&r.id)?,
                        git_oid: GitOid::parse_hex(&r.git_oid)?,
                        tree: Digest::parse(&r.tree)?,
                        parents,
                        project: r.project,
                        created_at_ms: r.created_at_ms,
                    },
                ))
            })
            .collect()
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.0
            .snapshot_reaches(&roots, &target.to_string())
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn reachable_snapshots(
        &self,
        roots: &[Digest],
    ) -> Result<std::collections::HashSet<Digest>, D6StoreError> {
        let roots: Vec<String> = roots.iter().map(Digest::to_string).collect();
        self.0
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
        self.0
            .reachable_snapshot_rows(&roots)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?
            .into_iter()
            .map(|r| {
                let parents = r
                    .parents
                    .iter()
                    .map(|s| Digest::parse(s))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((
                    Digest::parse(&r.id)?,
                    LedgerSnapshot {
                        id: Digest::parse(&r.id)?,
                        git_oid: GitOid::parse_hex(&r.git_oid)?,
                        tree: Digest::parse(&r.tree)?,
                        parents,
                        project: r.project,
                        created_at_ms: r.created_at_ms,
                    },
                ))
            })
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
        let exp = expected.map(Digest::to_string);
        let new_s = new_snapshot.to_string();
        let seq = self
            .0
            .cas_ref(
                project,
                name,
                Self::to_pg_kind(kind),
                exp.as_deref(),
                &new_s,
                reason,
            )
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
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
        let exp = expected_base.map(Digest::to_string);
        let new_s = new_snapshot.to_string();
        let seq = self
            .0
            .land_main_ref(project, name, exp.as_deref(), &new_s, task_id, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        u64::try_from(seq).map_err(|_| D6StoreError::Ledger(format!("negative ref seq: {seq}")))
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        let rows = self
            .0
            .list_refs(project)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        rows.into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: Self::from_pg_kind(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0
            .list_d6_projects()
            .map_err(|e| D6StoreError::Ledger(e.to_string()))
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        let retired = self
            .0
            .retire_project_refs(project, reason)
            .map_err(|e| D6StoreError::Ledger(e.to_string()))?;
        usize::try_from(retired)
            .map_err(|_| D6StoreError::Ledger(format!("negative retired ref count: {retired}")))
    }
}

fn binding_for(pg: &PostgresStore) -> GcFenceBinding {
    let ident = pg.database_identity().expect("db identity");
    GcFenceBinding {
        db_system_id: ident.db_system_id,
        db_oid: ident.db_oid,
        schema_name: ident.schema_name,
    }
}

fn publish_sample_main(cas: &CasMerkleStore, pg: &Arc<PostgresStore>, project: &str) {
    let (blob_digest, blob_size) = cas
        .put_bytes_blob(b"pub fn hello() -> i32 { 42 }\n")
        .expect("put blob");
    let tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(
                b"lib.rs".to_vec(),
                &blob_digest,
                blob_size,
            )])
            .expect("tree"),
        )
        .expect("put tree");
    let body = format_commit_body(
        "Spawn <spawn@example.invalid> 1700000000 +0000",
        "Spawn <spawn@example.invalid> 1700000000 +0000",
        "initial pure-d6 snapshot",
    );
    let ledger = TestPgRefLedger(Arc::clone(pg));
    cas.publish_snapshot(
        &ledger,
        &PublishRequest {
            project,
            ref_name: "main",
            kind: D6RefKind::Main,
            expected_ref: None,
            tree: &tree,
            parents: &[],
            commit_body: &body,
            created_at_ms: 1_700_000_000_000,
            reason: "test:seed",
            landing_task_id: None,
        },
    )
    .expect("publish sample main");
}

fn copy_cas_without_fence(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read src") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        if name == ".gc-fence" || name == ".lock" || name == ".refs-journal.lock" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type().expect("ft").is_dir() {
            copy_cas_without_fence(&from, &to);
        } else {
            fs::copy(&from, &to).expect("copy file");
        }
    }
}

#[test]
fn pure_d6_root_runs_verify_bundle_reconcile_and_gc_end_to_end() {
    let schema = TestSchema::new("storage_pure_d6_e2e");
    let db_url = schema_url(&schema);
    let pg = Arc::new(schema.store());
    let scratch = Scratch::new("pure_d6_e2e");
    let root = scratch.join("ws-root");
    fs::create_dir_all(&root).expect("mkdir root");

    claim_root(&root, WorkspaceBackend::D6).expect("claim fresh d6 root");
    assert_eq!(
        fs::read_to_string(root.join(BACKEND_MARKER)).expect("read marker"),
        "d6\n"
    );

    let cas_dir = root.join(".d6/cas");
    let cas = CasMerkleStore::open(&cas_dir).expect("open cas");
    assert!(cas_dir.join(CAS_MARKER).is_file());
    bind_store_gc_fence(&cas, &binding_for(&pg)).expect("bind .gc-fence");
    publish_sample_main(&cas, &pg, "proj-pure-d6");

    let root_s = root.to_string_lossy().into_owned();
    let bundle_out = scratch.join("backup/verify.bundle");
    let bundle_s = bundle_out.to_string_lossy().into_owned();

    let verify_json = run_spawn_json(
        &[
            "storage",
            "verify-bundle",
            "--bundle",
            &bundle_s,
            "--root",
            &root_s,
            "--json",
        ],
        &db_url,
    );
    assert_eq!(verify_json["action"], "verify_bundle");
    assert_eq!(verify_json["ok"], true);
    assert_eq!(verify_json["project"], "proj-pure-d6");
    assert_eq!(verify_json["snapshots_verified"], 1);
    assert_eq!(verify_json["refs_verified_count"], 1);
    assert!(bundle_out.is_file(), "verified bundle must be materialized");

    let reconcile_json = run_spawn_json(
        &["storage", "reconcile", "--root", &root_s, "--json"],
        &db_url,
    );
    assert_eq!(reconcile_json["action"], "reconcile");
    assert_eq!(reconcile_json["gc_fence_aligned"], true);

    let gc_json = run_spawn_json(
        &[
            "storage",
            "gc",
            "--root",
            &root_s,
            "--grace-secs",
            "1",
            "--json",
        ],
        &db_url,
    );
    assert_eq!(gc_json["action"], "gc");
    assert!(gc_json["roots"].as_u64().unwrap_or(0) >= 1);
}

#[test]
fn storage_cli_fails_closed_on_retired_cutover_cross_db_and_reconciles_lagging_restore() {
    let schema_a = TestSchema::new("storage_fence_a");
    let primary_url = schema_url(&schema_a);
    let pg_a = Arc::new(schema_a.store());
    let scratch = Scratch::new("fail_closed");
    let root_a = scratch.join("root-a");
    fs::create_dir_all(&root_a).expect("mkdir root-a");
    claim_root(&root_a, WorkspaceBackend::D6).expect("claim d6");
    let cas_a = CasMerkleStore::open(root_a.join(".d6/cas")).expect("open cas_a");
    bind_store_gc_fence(&cas_a, &binding_for(&pg_a)).expect("bind fence a");
    publish_sample_main(&cas_a, &pg_a, "proj-lag");

    // 1. Retired `cutover` subcommand is permanently removed.
    let cutover_out = run_spawn(&["storage", "cutover", "--status"], Some(&primary_url));
    assert!(!cutover_out.status.success());
    let cutover_err = String::from_utf8_lossy(&cutover_out.stderr);
    assert!(
        cutover_err.contains("unknown storage subcommand"),
        "{cutover_err}"
    );

    // 2. Zero grace period is refused fail-closed.
    let root_a_s = root_a.to_string_lossy().into_owned();
    let zero_grace = run_spawn(
        &["storage", "gc", "--root", &root_a_s, "--grace-secs", "0"],
        Some(&primary_url),
    );
    assert!(!zero_grace.status.success());
    assert!(
        String::from_utf8_lossy(&zero_grace.stderr).contains("at least 1"),
        "{}",
        String::from_utf8_lossy(&zero_grace.stderr)
    );

    // 3. Cross-DB schema fails closed against bound `.gc-fence`.
    let schema_b = TestSchema::new("storage_fence_b");
    let foreign_url = schema_url(&schema_b);
    let _pg_b = schema_b.store();
    let mismatch_out = run_spawn(
        &["storage", "gc", "--root", &root_a_s, "--grace-secs", "1"],
        Some(&foreign_url),
    );
    assert!(!mismatch_out.status.success());
    let mismatch_err = String::from_utf8_lossy(&mismatch_out.stderr);
    assert!(
        mismatch_err.contains("GC fence check failed"),
        "{mismatch_err}"
    );

    // 4. Lagging PG restore blocks `gc` until `spawn storage reconcile` catches up.
    let schema_restored = TestSchema::new("storage_restored");
    let db_restored_url = schema_url(&schema_restored);
    let pg_restored = Arc::new(schema_restored.store());
    let root_restored = scratch.join("root-restored");
    fs::create_dir_all(&root_restored).expect("mkdir root-restored");
    claim_root(&root_restored, WorkspaceBackend::D6).expect("claim restored");
    let cas_restored_dir = root_restored.join(".d6/cas");
    copy_cas_without_fence(&root_a.join(".d6/cas"), &cas_restored_dir);
    let cas_restored = CasMerkleStore::open(&cas_restored_dir).expect("open restored cas");
    bind_store_gc_fence(&cas_restored, &binding_for(&pg_restored)).expect("bind restored fence");

    let root_restored_s = root_restored.to_string_lossy().into_owned();
    let blocked_gc = run_spawn(
        &[
            "storage",
            "gc",
            "--root",
            &root_restored_s,
            "--grace-secs",
            "1",
        ],
        Some(&db_restored_url),
    );
    assert!(
        !blocked_gc.status.success(),
        "gc must refuse while PG ref seq lags behind refs.journal"
    );

    let rec_json = run_spawn_json(
        &["storage", "reconcile", "--root", &root_restored_s, "--json"],
        &db_restored_url,
    );
    assert_eq!(rec_json["gc_fence_aligned"], true);
    assert!(
        rec_json["entries_replayed"].as_u64().unwrap_or(0) >= 1,
        "{rec_json}"
    );

    let ok_gc = run_spawn_json(
        &[
            "storage",
            "gc",
            "--root",
            &root_restored_s,
            "--grace-secs",
            "1",
            "--json",
        ],
        &db_restored_url,
    );
    assert_eq!(ok_gc["action"], "gc");
    assert!(ok_gc["roots"].as_u64().unwrap_or(0) >= 1);
}
