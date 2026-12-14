//! Blackbox CLI and PostgreSQL/CAS integration tests for `spawn storage` (`reconcile`, `gc`, `verify-bundle`).

mod common;
#[path = "common/pg_ledger.rs"]
mod pg_ledger;
#[path = "common/pg_schema.rs"]
mod pg_schema;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use common::Scratch;
use pg_ledger::TestPgRefLedger;
use pg_schema::schema_url;
use serde_json::{Value, json};
use spawn_cas::{CAS_MARKER, GcFenceBinding, Tree, TreeEntry};
use spawn_host::{
    BACKEND_MARKER, CasMerkleStore, D6RefKind, PublishRequest, WorkspaceBackend,
    bind_store_gc_fence, claim_root, format_commit_body,
};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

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

fn scratch(tag: &str) -> Scratch {
    Scratch::new("storage", tag)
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

fn seed_d6_root(root_a: &Path, pg_a: &Arc<PostgresStore>) {
    fs::create_dir_all(root_a).unwrap();
    claim_root(root_a, WorkspaceBackend::D6).unwrap();
    assert_eq!(
        fs::read_to_string(root_a.join(BACKEND_MARKER)).unwrap(),
        "d6\n"
    );
    let cas_dir = root_a.join(".d6/cas");
    let cas = CasMerkleStore::open(&cas_dir).unwrap();
    assert!(cas_dir.join(CAS_MARKER).is_file());
    bind_fence(&cas, pg_a);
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
        &TestPgRefLedger(Arc::clone(pg_a)),
        &PublishRequest {
            project: "proj-pure-d6",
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

#[test]
fn pure_d6_verify_bundle_reconcile_gc_and_fail_closed_fence_e2e() {
    let (s_a, s_b, s_rest) = (
        TestSchema::new("storage_a"),
        TestSchema::new("storage_b"),
        TestSchema::new("storage_rest"),
    );
    let (url_a, url_b, url_rest) = (schema_url(&s_a), schema_url(&s_b), schema_url(&s_rest));
    let (pg_a, _pg_b, pg_rest) = (Arc::new(s_a.store()), s_b.store(), Arc::new(s_rest.store()));
    let sc = scratch("e2e");
    let root_a = sc.join("root-a");
    seed_d6_root(&root_a, &pg_a);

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
