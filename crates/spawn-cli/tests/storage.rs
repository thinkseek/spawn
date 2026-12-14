//! Blackbox CLI and PostgreSQL/CAS integration tests for `spawn storage` (`reconcile`, `gc`, `verify-bundle`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use spawn_cas::{CAS_MARKER, Digest, GcFenceBinding, GitOid, Tree, TreeEntry};
use spawn_host::{
    BACKEND_MARKER, CasMerkleStore, D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot,
    PublishRequest, RefLedger, WorkspaceBackend, bind_store_gc_fence, claim_root,
    format_commit_body,
};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{PostgresStore, RefKind, SnapshotRow};

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spawn-storage-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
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

fn schema_url(s: &TestSchema) -> String {
    let b = s.url();
    format!(
        "{b}{}options=-csearch_path%3D{}",
        if b.contains('?') { '&' } else { '?' },
        s.name()
    )
}

fn st_cmd(args: &[&str], db_url: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .arg("storage")
        .args(args)
        .env_remove("SPAWN_D6_CAS_DIR")
        .env_remove("SPAWN_WORKSPACE_ROOT")
        .env_remove("SPAWN_WORKSPACE_BACKEND")
        .env_remove("SPAWN_REPO")
        .env("SPAWN_DATABASE_URL", db_url)
        .output()
        .unwrap()
}

fn st_json(args: &[&str], db_url: &str) -> Value {
    let mut a = args.to_vec();
    a.push("--json");
    let out = st_cmd(&a, db_url);
    assert!(
        out.status.success(),
        "storage {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn le(e: impl std::fmt::Display) -> D6StoreError {
    D6StoreError::Ledger(e.to_string())
}
fn ds(v: &[Digest]) -> Vec<String> {
    v.iter().map(Digest::to_string).collect()
}

struct TestPgRefLedger(Arc<PostgresStore>);
impl TestPgRefLedger {
    const fn to_pg(k: D6RefKind) -> RefKind {
        match k {
            D6RefKind::Main => RefKind::Main,
            D6RefKind::Branch => RefKind::Branch,
            D6RefKind::Wip => RefKind::Wip,
            D6RefKind::Tag => RefKind::Tag,
        }
    }
    const fn from_pg(k: RefKind) -> D6RefKind {
        match k {
            RefKind::Main => D6RefKind::Main,
            RefKind::Branch => D6RefKind::Branch,
            RefKind::Wip => D6RefKind::Wip,
            RefKind::Tag => D6RefKind::Tag,
        }
    }
    fn parse(r: SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
        Ok(LedgerSnapshot {
            id: Digest::parse(&r.id)?,
            git_oid: GitOid::parse_hex(&r.git_oid)?,
            tree: Digest::parse(&r.tree)?,
            parents: r
                .parents
                .iter()
                .map(|s| Digest::parse(s))
                .collect::<Result<Vec<_>, _>>()?,
            project: r.project,
            created_at_ms: r.created_at_ms,
        })
    }
}
impl RefLedger for TestPgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        proj: &str,
        ms: i64,
    ) -> Result<Digest, D6StoreError> {
        Ok(Digest::parse(
            &self
                .0
                .record_snapshot(
                    &id.to_string(),
                    &oid.to_hex(),
                    &tree.to_string(),
                    &ds(parents),
                    proj,
                    ms,
                )
                .map_err(le)?,
        )?)
    }
    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot(&id.to_string())
            .map_err(le)?
            .map(Self::parse)
            .transpose()
    }
    fn get_snapshot_by_oid(&self, oid: &GitOid) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot_by_oid(&oid.to_hex())
            .map_err(le)?
            .map(Self::parse)
            .transpose()
    }
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        self.0
            .snapshots_by_ids(&ds(ids))
            .map_err(le)?
            .into_iter()
            .map(|r| Self::parse(r).map(|s| (s.id.clone(), s)))
            .collect()
    }
    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        self.0
            .snapshot_reaches(&ds(roots), &target.to_string())
            .map_err(le)
    }
    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        self.0
            .reachable_snapshots(&ds(roots))
            .map_err(le)?
            .into_iter()
            .map(|id| Digest::parse(&id).map_err(le))
            .collect()
    }
    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        self.0
            .reachable_snapshot_rows(&ds(roots))
            .map_err(le)?
            .into_iter()
            .map(|r| Self::parse(r).map(|s| (s.id.clone(), s)))
            .collect()
    }
    fn cas_ref(
        &self,
        proj: &str,
        name: &str,
        kind: D6RefKind,
        exp: Option<&Digest>,
        new_s: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let e = exp.map(Digest::to_string);
        u64::try_from(
            self.0
                .cas_ref(
                    proj,
                    name,
                    Self::to_pg(kind),
                    e.as_deref(),
                    &new_s.to_string(),
                    reason,
                )
                .map_err(le)?,
        )
        .map_err(|_| le("neg"))
    }
    fn land_main_ref(
        &self,
        proj: &str,
        name: &str,
        exp: Option<&Digest>,
        new_s: &Digest,
        task: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let e = exp.map(Digest::to_string);
        u64::try_from(
            self.0
                .land_main_ref(proj, name, e.as_deref(), &new_s.to_string(), task, reason)
                .map_err(le)?,
        )
        .map_err(|_| le("neg"))
    }
    fn list_refs(&self, proj: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.0
            .list_refs(proj)
            .map_err(le)?
            .into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: Self::from_pg(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }
    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0.list_d6_projects().map_err(le)
    }
    fn retire_project_refs(&self, proj: &str, reason: &str) -> Result<usize, D6StoreError> {
        usize::try_from(self.0.retire_project_refs(proj, reason).map_err(le)?)
            .map_err(|_| le("neg"))
    }
}

fn bind_fence(cas: &CasMerkleStore, pg: &PostgresStore) {
    let id = pg.database_identity().unwrap();
    bind_store_gc_fence(
        cas,
        &GcFenceBinding {
            db_system_id: id.db_system_id,
            db_oid: id.db_oid,
            schema_name: id.schema_name,
        },
    )
    .unwrap();
}

fn bind_and_seed(root: &Path, pg: &Arc<PostgresStore>, project: &str) {
    fs::create_dir_all(root).unwrap();
    claim_root(root, WorkspaceBackend::D6).unwrap();
    assert_eq!(
        fs::read_to_string(root.join(BACKEND_MARKER)).unwrap(),
        "d6\n"
    );
    let cas_dir = root.join(".d6/cas");
    let cas = CasMerkleStore::open(&cas_dir).unwrap();
    assert!(cas_dir.join(CAS_MARKER).is_file());
    bind_fence(&cas, pg);
    let (bd, bsz) = cas
        .put_bytes_blob(b"pub fn hello() -> i32 { 42 }\n")
        .unwrap();
    let tree = cas
        .put_tree_cached(
            &Tree::from_entries(vec![TreeEntry::file(b"lib.rs".to_vec(), &bd, bsz)]).unwrap(),
        )
        .unwrap();
    let body = format_commit_body(
        "Spawn <s@example.invalid> 1700000000 +0000",
        "Spawn <s@example.invalid> 1700000000 +0000",
        "init",
    );
    cas.publish_snapshot(
        &TestPgRefLedger(Arc::clone(pg)),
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
    .unwrap();
}

fn copy_cas_without_fence(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let n = e.file_name();
        if n == ".gc-fence" || n == ".lock" || n == ".refs-journal.lock" {
            continue;
        }
        if e.file_type().unwrap().is_dir() {
            copy_cas_without_fence(&e.path(), &dst.join(&n));
        } else {
            fs::copy(e.path(), dst.join(&n)).unwrap();
        }
    }
}

#[test]
fn pure_d6_verify_bundle_reconcile_gc_and_fail_closed_fence_e2e() {
    let (s_a, s_b, s_rest) = (
        TestSchema::new("storage_a"),
        TestSchema::new("storage_b"),
        TestSchema::new("storage_rest"),
    );
    let (url_a, url_b, url_rest) = (schema_url(&s_a), schema_url(&s_b), schema_url(&s_rest));
    let (pg_a, _pg_b, pg_rest) = (Arc::new(s_a.store()), s_b.store(), Arc::new(s_rest.store()));
    let sc = Scratch::new("e2e");
    let root_a = sc.join("root-a");
    bind_and_seed(&root_a, &pg_a, "proj-pure-d6");
    let root_a_s = root_a.to_string_lossy().into_owned();

    let bundle = sc.join("backup/verify.bundle");
    let vj = st_json(
        &[
            "verify-bundle",
            "--bundle",
            &bundle.to_string_lossy(),
            "--root",
            &root_a_s,
        ],
        &url_a,
    );
    assert_eq!(
        (
            &vj["ok"],
            &vj["project"],
            &vj["snapshots_verified"],
            bundle.is_file()
        ),
        (&json!(true), &json!("proj-pure-d6"), &json!(1), true)
    );
    assert_eq!(
        st_json(&["reconcile", "--root", &root_a_s], &url_a)["gc_fence_aligned"],
        true
    );
    assert!(
        st_json(&["gc", "--root", &root_a_s, "--grace-secs", "1"], &url_a)["roots"]
            .as_u64()
            .unwrap()
            >= 1
    );

    for (args, url, needle) in [
        (
            &["cutover", "--status"][..],
            &url_a,
            "unknown storage subcommand",
        ),
        (
            &["gc", "--root", &root_a_s, "--grace-secs", "0"],
            &url_a,
            "at least 1",
        ),
        (
            &["gc", "--root", &root_a_s, "--grace-secs", "1"],
            &url_b,
            "GC fence check failed",
        ),
    ] {
        assert!(String::from_utf8_lossy(&st_cmd(args, url).stderr).contains(needle));
    }

    let restored = sc.join("root-restored");
    fs::create_dir_all(&restored).unwrap();
    claim_root(&restored, WorkspaceBackend::D6).unwrap();
    copy_cas_without_fence(&root_a.join(".d6/cas"), &restored.join(".d6/cas"));
    bind_fence(
        &CasMerkleStore::open(restored.join(".d6/cas")).unwrap(),
        &pg_rest,
    );
    let rest_s = restored.to_string_lossy().into_owned();
    assert!(
        !st_cmd(&["gc", "--root", &rest_s, "--grace-secs", "1"], &url_rest)
            .status
            .success()
    );
    let rec = st_json(&["reconcile", "--root", &rest_s], &url_rest);
    assert!(rec["gc_fence_aligned"] == true && rec["entries_replayed"].as_u64().unwrap() >= 1);
    assert!(
        st_json(&["gc", "--root", &rest_s, "--grace-secs", "1"], &url_rest)["roots"]
            .as_u64()
            .unwrap()
            >= 1
    );
}
