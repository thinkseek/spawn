//! Consolidated storage-lifecycle contract matrix (objectives 065/085/173/177, D6 Phase 4 #113):
//! host storage/core-lines/database_size telemetry, D6 `spawn_snapshots`/`spawn_refs`/`spawn_ref_log`
//! idempotency, concurrency, CAS/main-gate landing, retirement, GC marking, reachability, RBAC, and
//! history-rewrite `commit_map` translation across requests/folds/checkpoints.

use std::sync::{Arc, Barrier};
use std::thread;

use serde_json::{Value, json};
use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::{EventLog, StoreError};
use spawn_postgres::{PushRequest, RefKind, SnapshotState};

mod common;
use common::{admin, as_login, migrate_warnings, store};

const MIB: i64 = 1024 * 1024;
fn sha256(fill: &str) -> String {
    format!("sha256:{}", fill.repeat(32))
}
fn oid(fill: &str) -> String {
    fill.repeat(20)
}

#[test]
fn host_storage_carrying_windows_core_lines_and_database_size() {
    let (store, schema) = store("storage_telemetry");
    let mut db = admin(&schema);
    let mk = |arch: i64, db_bytes: Option<i64>| {
        let mut v = json!({"type": "host.storage", "archive_bytes": arch, "archive_files": 3, "projects_bytes": MIB, "projects_files": 40});
        if let Some(d) = db_bytes {
            v["database_bytes"] = json!(d);
        }
        v
    };
    for (at, rec) in [
        (500_i64, mk(4 * MIB, Some(90 * MIB))),
        (1000, mk(5 * MIB, None)),
        (3000, mk(6 * MIB, Some(100 * MIB))),
    ] {
        let id = store.host_record(&rec).unwrap();
        db.execute(
            "update spawn_events set recorded_at_ms=$1 where id=$2",
            &[&at, &id],
        )
        .unwrap();
    }
    assert!(store.host_record(&json!({"type": "host.storage", "archive_bytes": 1, "archive_files": 1, "projects_bytes": "bad", "projects_files": 1})).is_err());

    let r = store.host_storage(800, 3000).unwrap();
    assert_eq!(
        (
            &r["oldest"]["at_ms"],
            &r["carrying"]["database_bytes"]["at_ms"],
            &r["carrying"]["database_bytes"]["database_bytes"]
        ),
        (&json!(1000), &json!(3000), &json!(100 * MIB))
    );
    assert_eq!(
        store.host_storage(10_000, 0).unwrap()["oldest"],
        Value::Null
    );

    // Core lines sample + first_core_lines_value + database_size.
    let cl_id = store
        .host_record(&json!({"type": "host.core_lines", "values": {"storage.db_bytes": 42}}))
        .unwrap();
    db.execute(
        "update spawn_events set recorded_at_ms=2000 where id=$1",
        &[&cl_id],
    )
    .unwrap();
    assert_eq!(
        store.host_core_lines(0).unwrap().as_array().unwrap().len(),
        1
    );
    assert!(
        store
            .first_core_lines_value("storage.db_bytes")
            .unwrap()
            .is_some()
    );
    let sz = store.database_size().unwrap();
    assert!(sz["bytes"].as_i64().unwrap() > 0 && sz["tables"].as_array().unwrap().len() <= 5);
}

#[test]
fn d6_snapshots_cas_refs_landing_retire_gc_reachability_and_rbac() {
    let (store, schema) = store("d6_refs_matrix");
    let mut db = admin(&schema);
    let (s0, tree) = (sha256("00"), sha256("ee"));
    let (o0, o1) = (oid("a0"), oid("a1"));

    // Idempotent record, conflict rejection, immutability, concurrent same git_oid -> canonical id.
    assert_eq!(
        store
            .record_snapshot(&s0, &o0, &tree, &[], "proj-a", 1)
            .unwrap(),
        s0
    );
    assert_eq!(
        store
            .record_snapshot(&s0, &o0, &tree, &[], "proj-a", 1)
            .unwrap(),
        s0
    );
    assert!(
        matches!(store.record_snapshot(&s0, &o0, &sha256("ff"), &[], "proj-a", 1), Err(StoreError::Backend(m)) if m.contains("23505"))
    );
    assert_eq!(
        db.execute("delete from spawn_snapshots where id=$1", &[&s0])
            .unwrap_err()
            .as_db_error()
            .map(|d| d.code().code()),
        Some("42501")
    );
    assert!(migrate_warnings(&schema).is_empty());

    let bar = Arc::new(Barrier::new(4));
    let race_ids: Vec<String> = (0..4u8)
        .map(|i| {
            let s = schema.store();
            let b = bar.clone();
            let (tr, p, o) = (tree.clone(), s0.clone(), o1.clone());
            thread::spawn(move || {
                let id = format!("sha256:{i:02x}{}", "c".repeat(62));
                b.wait();
                s.record_snapshot(
                    &id,
                    &o,
                    &tr,
                    std::slice::from_ref(&p),
                    "proj-a",
                    10 + i64::from(i),
                )
                .unwrap()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    assert!(race_ids.windows(2).all(|w| w[0] == w[1]));
    let canon = race_ids[0].clone();

    // CAS refs block direct main mutation; land_main_ref bootstraps once then requires accepted task on project.
    assert_eq!(
        store
            .land_main_ref("proj-a", "main", None, &s0, None, "bootstrap")
            .unwrap(),
        1
    );
    assert!(matches!(
        store.cas_ref(
            "proj-a",
            "main",
            RefKind::Branch,
            Some(&s0),
            &canon,
            "bypass"
        ),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.land_main_ref("proj-a", "main", None, &canon, None, "re-boot"),
        Err(StoreError::Rejected(_))
    ));

    let m = store
        .mission_add("D6", &json!(["/tmp/proj-a.git"]), "human")
        .unwrap();
    store
        .mission_configure(m, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let t = store
        .task_assign(m, "ephemeral", "w", "b", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported(t, "done").unwrap());
    store.integrator_record(&json!({"type": "task.gated", "id": t, "revision": 0, "verdict": "accepted", "base": o0, "candidate": o1, "project": "proj-a"})).unwrap();
    assert!(
        store
            .land_main_ref("proj-a", "main", Some(&s0), &canon, Some(t), "land")
            .unwrap()
            > 1
    );
    assert!(
        store
            .land_main_ref("proj-other", "main", None, &s0, Some(t), "wrong proj")
            .is_err()
    );

    assert_d6_reachability_gc_and_retire(&store, &schema, &s0, &canon, &tree);
}

fn assert_d6_reachability_gc_and_retire(
    store: &spawn_postgres::PostgresStore,
    schema: &common::Schema,
    s0: &str,
    canon: &str,
    tree: &str,
) {
    let (s2, s3, o2, o3) = (sha256("22"), sha256("33"), oid("a2"), oid("a3"));
    // Reachability (chain + unreferenced GC marking) + batch reads + project listing + retire.
    store
        .record_snapshot(&s2, &o2, tree, &[canon.to_string()], "proj-a", 20)
        .unwrap();
    store
        .record_snapshot(&s3, &o3, tree, &[], "proj-a", 21)
        .unwrap();
    store
        .cas_ref("proj-a", "w/1", RefKind::Branch, None, &s2, "work")
        .unwrap();
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&s2), s0)
            .unwrap()
    );
    assert!(
        !store
            .snapshot_reaches(std::slice::from_ref(&s2), &s3)
            .unwrap()
    );
    assert_eq!(
        store
            .snapshots_by_ids(&[s0.to_string(), s3.clone()])
            .unwrap()
            .len(),
        2
    );
    assert_eq!(store.list_d6_projects().unwrap(), vec!["proj-a"]);
    let marked: i32 = admin(schema)
        .query_one(
            "select spawn_snapshot_mark_collected($1)",
            &[&vec![s2.clone(), s3.clone()]],
        )
        .unwrap()
        .get(0);
    assert_eq!(marked, 1);
    assert_eq!(
        (
            store.get_snapshot(&s2).unwrap().unwrap().state,
            store.get_snapshot(&s3).unwrap().unwrap().state
        ),
        (SnapshotState::Live, SnapshotState::Collected)
    );

    let seq0 = store.latest_ref_log_seq().unwrap();
    assert_eq!(store.retire_project_refs("proj-a", "rollback").unwrap(), 2);
    assert!(store.list_refs(Some("proj-a")).unwrap().is_empty());
    assert!(store.latest_ref_log_seq().unwrap() > seq0);
    assert!(store.database_identity().unwrap().db_oid > 0);
    assert!(
        as_login(schema, "spawn_reader")
            .execute("delete from spawn_refs", &[])
            .is_err()
    );
}

#[test]
fn commit_map_loads_once_and_translates_requests_folds_and_checkpoints() {
    let (store, schema) = store("commit_map_matrix");
    let src = "/tmp/commit-map.git";
    let (m0, m1, m1n, x, xn, e) = (
        oid("a0"),
        oid("b1"),
        oid("c1"),
        oid("e3"),
        oid("f3"),
        oid("d2"),
    );

    let mission = store.mission_add("CM", &json!([src]), "human").unwrap();
    store
        .mission_configure(mission, Some("/s"), "gate", None, None, &[])
        .unwrap();
    let t = store
        .task_assign(mission, "ephemeral", "w", "b", "default")
        .unwrap();
    store.task_delivered(t, 1).unwrap();
    assert!(store.task_reported_with(t, "done", Some(&x)).unwrap());
    store.integrator_record(&json!({"type": "task.gated", "revision": 0, "id": t, "verdict": "aborted", "base": m1, "reason": "died"})).unwrap();
    let req = store
        .source_push_request(
            src,
            &x,
            &format!("refs/spawn-owner/{x}"),
            &PushRequest::default(),
        )
        .unwrap();

    let agent = format!("agent_worker_w_{t}");
    store
        .append(NewEvent {
            agent_id: AgentId::new(&agent).unwrap(),
            session_id: SessionId::new(format!("session_worker_w_{t}")).unwrap(),
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some("cp-1".into()),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::TurnStopped,
                artifact: ArtifactRef {
                    project: "missions".into(),
                    branch: BranchName::new(&agent).unwrap(),
                    commit: CommitId::new(x.clone()).unwrap(),
                },
                files: Vec::new(),
            },
        })
        .unwrap();

    // Load map once (idempotent for identical pairs, refuses change); owner-only.
    let pairs = vec![
        (m0.clone(), Some(m0.clone())),
        (m1.clone(), Some(m1n.clone())),
        (e.clone(), None),
        (x.clone(), Some(xn.clone())),
    ];
    assert_eq!(store.commit_map_size().unwrap(), 0);
    assert_eq!(store.commit_map_load(&pairs).unwrap(), (4, true));
    assert_eq!(store.commit_map_load(&pairs).unwrap(), (4, false));
    assert!(
        store
            .commit_map_load(&[(m1.clone(), Some(m0.clone()))])
            .is_err()
    );
    assert!(
        as_login(&schema, "spawn_reader")
            .query_one("select spawn_commit_now($1)", &[&x])
            .unwrap()
            .get::<_, String>(0)
            == xn
    );

    // Owner push request, reported commit, and latest checkpoint all read as translated new commits.
    let pending = store.source_pushes_pending().unwrap();
    assert_eq!(
        (&pending[0]["request"], &pending[0]["commit"]),
        (&json!(req), &json!(xn))
    );
    assert_eq!(
        store.main_landing(src, &m1n, None).unwrap()["owner_requests"][0]["commit"],
        json!(xn)
    );
    assert_eq!(
        store.reported_commit(t).unwrap().as_deref(),
        Some(xn.as_str())
    );
    assert_eq!(
        store.latest_checkpoint(&agent).unwrap().as_deref(),
        Some(xn.as_str())
    );
    assert_eq!(store.commit_now(&x).unwrap().as_deref(), Some(xn.as_str()));
    assert_eq!(store.commit_map_olds().unwrap().len(), 3);
}
