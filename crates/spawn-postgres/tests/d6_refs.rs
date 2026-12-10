//! D6 Phase 4 Step 1 (`#113` Fine Item 7.2): `spawn_snapshots`, `spawn_refs`,
//! `spawn_ref_log`, owner-only CAS / landing functions, GC collection marking,
//! and least-privilege role isolation.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use serde_json::json;
use spawn_core::port::StoreError;
use spawn_postgres::{PostgresStore, RefKind, SnapshotState};

mod common;
use common::{admin, as_login, migrate_warnings, store};

use std::collections::BTreeSet;

fn sha256_of_hex(fill: &str) -> String {
    format!("sha256:{}", fill.repeat(32))
}

fn oid_of_hex(fill: &str) -> String {
    fill.repeat(20)
}

fn setup_accepted_task(
    store: &PostgresStore,
    source: &str,
    project: &str,
    base_oid: &str,
    candidate_oid: &str,
) -> i64 {
    let mission = store
        .mission_add("D6 landing test", &json!([source]), "human")
        .expect("add mission");
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
        .expect("configure mission");
    let task = store
        .task_assign(mission, "ephemeral", "w_d6", "land work", "default")
        .expect("assign task");
    store.task_delivered(task, 1).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    store
        .integrator_record(&json!({
            "type": "task.gated",
            "id": task,
            "revision": 0,
            "verdict": "accepted",
            "base": base_oid,
            "candidate": candidate_oid,
            "project": project,
        }))
        .expect("accepted verdict");
    task
}

fn assert_forbidden_sqlstate(res: Result<u64, postgres::Error>) {
    let err = res.expect_err("expected 42501 refusal");
    assert_eq!(err.as_db_error().map(|db| db.code().code()), Some("42501"));
}

#[test]
fn snapshot_record_is_idempotent_and_rejects_conflicts_or_direct_mutations() {
    let (store, schema) = store("d6_snapshots");
    let snap1 = sha256_of_hex("11");
    let oid1 = oid_of_hex("aa");
    let tree1 = sha256_of_hex("22");
    let parents = vec![sha256_of_hex("00")];

    assert_eq!(
        store
            .record_snapshot(&snap1, &oid1, &tree1, &parents, "proj-a", 1_700_000_000_000)
            .expect("record snapshot"),
        snap1
    );
    assert_eq!(
        store
            .record_snapshot(&snap1, &oid1, &tree1, &parents, "proj-a", 1_700_000_000_000)
            .expect("idempotent replay"),
        snap1
    );
    let err = store
        .record_snapshot(
            &snap1,
            &oid1,
            &sha256_of_hex("33"),
            &parents,
            "proj-a",
            1_700_000_000_000,
        )
        .expect_err("conflicting tree rejected");
    assert!(matches!(err, StoreError::Backend(ref msg) if msg.contains("23505")));

    let snap2 = sha256_of_hex("44");
    let err = store
        .record_snapshot(&snap2, &oid1, &tree1, &[], "proj-a", 1_700_000_000_001)
        .expect_err("duplicate git_oid rejected");
    assert!(matches!(err, StoreError::Backend(ref msg) if msg.contains("23505")));
    assert!(
        store
            .record_snapshot("bad", &oid_of_hex("bb"), &tree1, &[], "proj-a", 1)
            .is_err()
    );
    assert!(
        store
            .record_snapshot(
                &snap2,
                &oid_of_hex("bb"),
                &tree1,
                &["not-a-digest".to_string()],
                "proj-a",
                1
            )
            .is_err()
    );

    let got = store
        .get_snapshot(&snap1)
        .expect("get_snapshot")
        .expect("row present");
    assert_eq!(
        (&got.id, &got.git_oid, &got.tree, &got.parents, got.state),
        (&snap1, &oid1, &tree1, &parents, SnapshotState::Live)
    );
    assert_eq!(
        store
            .get_snapshot_by_oid(&oid1)
            .expect("get_snapshot_by_oid")
            .as_ref(),
        Some(&got)
    );

    let mut client = admin(&schema);
    assert_forbidden_sqlstate(client.execute(
        "update spawn_snapshots set project = 'evil' where id = $1",
        &[&snap1],
    ));
    assert_forbidden_sqlstate(
        client.execute("delete from spawn_snapshots where id = $1", &[&snap1]),
    );
    assert!(
        client.batch_execute("truncate spawn_snapshots").is_err(),
        "truncate without cascade refused"
    );
    assert_forbidden_sqlstate(
        client
            .batch_execute("truncate spawn_snapshots cascade")
            .map(|()| 0),
    );

    assert!(migrate_warnings(&schema).is_empty());
    store.migrate().expect("idempotent migrate");
    assert_eq!(store.get_snapshot(&snap1).expect("read"), Some(got));
}

/// Regression: concurrent workers commit identical synthetic trees within the
/// same 1 s Git timestamp, so they project the same `git_oid` under distinct
/// ids / `created_at_ms`. `spawn_snapshot_record` used `on conflict (id)`, so
/// the `spawn_snapshots_git_oid_key` collision surfaced as a raw `23505`.
/// Now every writer gets the canonical id back and can move a ref through it.
#[test]
fn snapshot_record_returns_canonical_id_for_concurrent_same_git_oid() {
    let schema = common::Schema::new("d6_snap_race");
    let tree = sha256_of_hex("2a");
    let parent = sha256_of_hex("2b");
    let oid = oid_of_hex("c7");
    let first = schema.store();
    let parent_oid = oid_of_hex("c6");
    first
        .record_snapshot(&parent, &parent_oid, &tree, &[], "proj-race", 1)
        .expect("parent");

    let writers = 8_u8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(usize::from(writers)));
    let handles: Vec<_> = (0..writers)
        .map(|i| {
            let store = schema.store();
            let barrier = barrier.clone();
            let (tree, parent, oid) = (tree.clone(), parent.clone(), oid.clone());
            std::thread::spawn(move || {
                let id = format!("sha256:{:02x}{}", i, "e".repeat(62));
                barrier.wait();
                let got = store
                    .record_snapshot(
                        &id,
                        &oid,
                        &tree,
                        std::slice::from_ref(&parent),
                        "proj-race",
                        1_700_000_000_000 + i64::from(i),
                    )
                    .expect("same commit recorded concurrently returns canonical id");
                store
                    .cas_ref(
                        "proj-race",
                        &format!("w/{i}"),
                        RefKind::Branch,
                        None,
                        &got,
                        "race",
                    )
                    .expect("canonical id satisfies the snapshot FK");
                got
            })
        })
        .collect();
    let ids: Vec<String> = handles
        .into_iter()
        .map(|h| h.join().expect("writer thread"))
        .collect();
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "one canonical id: {ids:?}"
    );
    let row = first
        .get_snapshot_by_oid(&oid)
        .expect("by oid")
        .expect("row present");
    assert_eq!(row.id, ids[0]);

    // Sequential replay under yet another id and timestamp is idempotent too.
    let late = sha256_of_hex("9f");
    assert_eq!(
        first
            .record_snapshot(
                &late,
                &oid,
                &tree,
                std::slice::from_ref(&parent),
                "proj-race",
                7
            )
            .expect("late replay"),
        ids[0]
    );
    // Same id, other timestamp: the recorded row's created_at_ms is kept.
    assert_eq!(
        first
            .record_snapshot(
                &ids[0],
                &oid,
                &tree,
                std::slice::from_ref(&parent),
                "proj-race",
                42
            )
            .expect("same id, other timestamp"),
        ids[0]
    );
    assert_eq!(
        first.get_snapshot(&ids[0]).expect("read").expect("row"),
        row
    );
    assert!(first.get_snapshot(&late).expect("read").is_none());
}

#[test]
fn snapshot_record_still_refuses_conflicting_git_oid_content() {
    let (store, _schema) = store("d6_snap_conflict");
    let first = sha256_of_hex("51");
    let other = sha256_of_hex("52");
    let tree = sha256_of_hex("53");
    let oid = oid_of_hex("d1");
    store
        .record_snapshot(&first, &oid, &tree, &[], "proj-c", 10)
        .expect("first");

    let mismatches: [(String, Vec<String>); 2] = [
        (sha256_of_hex("54"), vec![]),
        (tree.clone(), vec![first.clone()]),
    ];
    for (t, parents) in &mismatches {
        let err = store
            .record_snapshot(&other, &oid, t, parents, "proj-c", 11)
            .expect_err("conflicting git_oid content refused");
        assert!(
            matches!(err, StoreError::Backend(ref msg) if msg.contains("23505")),
            "{err:?}"
        );
    }
    // The same content recorded by another project (another spelling of the
    // same source) is the canonical row, not a conflict: a snapshot is its
    // content, and its project is the first writer's.
    for id in [&other, &first] {
        assert_eq!(
            store
                .record_snapshot(id, &oid, &tree, &[], "proj-other", 12)
                .expect("the same content from another project"),
            first
        );
    }
    assert_eq!(
        store
            .get_snapshot(&first)
            .expect("read")
            .expect("the canonical row")
            .project,
        "proj-c",
        "the first writer's project stays"
    );
    // Same id, different git_oid: still refused.
    let err = store
        .record_snapshot(&first, &oid_of_hex("d2"), &tree, &[], "proj-c", 10)
        .expect_err("same id, other git_oid refused");
    assert!(matches!(err, StoreError::Backend(ref msg) if msg.contains("23505")));
    assert!(store.get_snapshot(&other).expect("read").is_none());
}

fn record_three_snapshots(store: &PostgresStore, project: &str) -> (String, String, String) {
    let tree = sha256_of_hex("aa");
    let snap1 = sha256_of_hex("11");
    let snap2 = sha256_of_hex("22");
    let snap3 = sha256_of_hex("33");
    store
        .record_snapshot(&snap1, &oid_of_hex("11"), &tree, &[], project, 100)
        .expect("snap1");
    store
        .record_snapshot(
            &snap2,
            &oid_of_hex("22"),
            &tree,
            std::slice::from_ref(&snap1),
            project,
            200,
        )
        .expect("snap2");
    store
        .record_snapshot(
            &snap3,
            &oid_of_hex("33"),
            &tree,
            std::slice::from_ref(&snap2),
            project,
            300,
        )
        .expect("snap3");
    (snap1, snap2, snap3)
}

#[test]
fn cas_ref_blocks_main_and_enforces_cas_and_append_only_log() {
    let (store, schema) = store("d6_cas_refs");
    let (snap1, snap2, snap3) = record_three_snapshots(&store, "proj-b");

    assert!(matches!(
        store.cas_ref("proj-b", "main", RefKind::Main, None, &snap1, "illegal"),
        Err(StoreError::Rejected(_))
    ));
    assert_eq!(
        store
            .cas_ref(
                "proj-b",
                "feat/x",
                RefKind::Branch,
                None,
                &snap1,
                "create branch"
            )
            .expect("create branch"),
        1
    );
    assert!(matches!(
        store.cas_ref("proj-b", "feat/x", RefKind::Branch, None, &snap2, "dup"),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.cas_ref(
            "proj-b",
            "feat/x",
            RefKind::Branch,
            Some(&snap3),
            &snap2,
            "stale cas",
        ),
        Err(StoreError::Rejected(_))
    ));
    assert_eq!(
        store
            .cas_ref(
                "proj-b",
                "feat/x",
                RefKind::Branch,
                Some(&snap1),
                &snap2,
                "checkpoint",
            )
            .expect("advance branch"),
        2
    );
    assert_eq!(
        store
            .cas_ref(
                "proj-b",
                "wip/feat/x",
                RefKind::Wip,
                None,
                &snap3,
                "tmpfs flush"
            )
            .expect("create wip"),
        3
    );
    assert_eq!(store.latest_ref_log_seq().expect("latest seq"), 3);

    let refs = store.list_refs(Some("proj-b")).expect("list_refs");
    assert_eq!(refs.len(), 2);
    assert_eq!(
        (&refs[0].name, refs[0].kind, &refs[0].snapshot),
        (&"feat/x".to_string(), RefKind::Branch, &snap2)
    );
    assert_eq!(
        (&refs[1].name, refs[1].kind, &refs[1].snapshot),
        (&"wip/feat/x".to_string(), RefKind::Wip, &snap3)
    );

    let log = store.list_ref_log_after(1).expect("log after 1");
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].old_snapshot.as_deref(), Some(snap1.as_str()));
    assert_eq!(log[0].new_snapshot, snap2);
    assert_eq!(log[1].old_snapshot, None);
    assert_eq!(log[1].new_snapshot, snap3);

    let mut client = admin(&schema);
    assert_forbidden_sqlstate(client.execute(
        "update spawn_ref_log set reason = 'tampered' where seq = 1",
        &[],
    ));
    assert_forbidden_sqlstate(client.execute("delete from spawn_ref_log where seq = 1", &[]));
    assert_forbidden_sqlstate(client.batch_execute("truncate spawn_ref_log").map(|()| 0));
}

#[test]
#[allow(clippy::too_many_lines)] // every gate refusal, then the accepted land
fn land_main_ref_requires_exact_accepted_gate_verdict_and_blocks_cas_ref() {
    let (store, _schema) = store("d6_land_main");
    let tree = sha256_of_hex("bb");
    let (base_snap, base_oid) = (sha256_of_hex("10"), oid_of_hex("1a"));
    let (cand_snap, cand_oid) = (sha256_of_hex("20"), oid_of_hex("2b"));
    let (wrong_snap, wrong_oid) = (sha256_of_hex("30"), oid_of_hex("3c"));

    store
        .record_snapshot(&base_snap, &base_oid, &tree, &[], "proj-main", 100)
        .expect("base_snap");
    store
        .record_snapshot(
            &cand_snap,
            &cand_oid,
            &tree,
            std::slice::from_ref(&base_snap),
            "proj-main",
            200,
        )
        .expect("cand_snap");
    store
        .record_snapshot(
            &wrong_snap,
            &wrong_oid,
            &tree,
            std::slice::from_ref(&base_snap),
            "proj-main",
            300,
        )
        .expect("wrong_snap");

    assert_eq!(
        store
            .land_main_ref("proj-main", "main", None, &base_snap, None, "bootstrap")
            .expect("bootstrap main"),
        1
    );
    assert!(matches!(
        store.land_main_ref("proj-main", "main", None, &cand_snap, None, "re-bootstrap"),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.cas_ref(
            "proj-main",
            "main",
            RefKind::Branch,
            Some(&base_snap),
            &cand_snap,
            "bypass",
        ),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.land_main_ref(
            "proj-main",
            "main",
            Some(&base_snap),
            &cand_snap,
            None,
            "no-task"
        ),
        Err(StoreError::Rejected(_))
    ));

    let task = setup_accepted_task(
        &store,
        "/tmp/proj-main.git",
        "proj-main",
        &base_oid,
        &cand_oid,
    );
    assert!(matches!(
        store.land_main_ref(
            "proj-main",
            "main",
            Some(&base_snap),
            &wrong_snap,
            Some(task),
            "wrong-cand",
        ),
        Err(StoreError::Rejected(_))
    ));
    assert_eq!(
        store
            .land_main_ref(
                "proj-main",
                "main",
                Some(&base_snap),
                &cand_snap,
                Some(task),
                "gate accepted",
            )
            .expect("land main"),
        2
    );

    let refs = store.list_refs(Some("proj-main")).expect("list_refs");
    assert_eq!(refs.len(), 1);
    assert_eq!(
        (refs[0].kind, &refs[0].snapshot),
        (RefKind::Main, &cand_snap)
    );
}

/// Review probe (D1): a landed task belongs to the project whose rows its
/// base and candidate are. B may name A's content-addressed snapshots (a row
/// is storage, not a grant), but mission A's accepted task must not advance
/// B's main even when every OID matches.
#[test]
fn land_main_ref_refuses_a_task_from_another_project() {
    let (store, _schema) = store("d6_land_cross_project");
    let tree = sha256_of_hex("bb");
    let (base, base_oid) = (sha256_of_hex("10"), oid_of_hex("1a"));
    let (cand, cand_oid) = (sha256_of_hex("20"), oid_of_hex("2b"));
    store
        .record_snapshot(&base, &base_oid, &tree, &[], "a-bound", 100)
        .expect("A's base");
    store
        .record_snapshot(
            &cand,
            &cand_oid,
            &tree,
            std::slice::from_ref(&base),
            "a-bound",
            200,
        )
        .expect("A's candidate");
    store
        .land_main_ref("a-bound", "main", None, &base, None, "bootstrap")
        .expect("bootstrap A main");
    // B's main names A's row: shared storage, which grants B nothing.
    store
        .land_main_ref("b-bound", "main", None, &base, None, "bootstrap")
        .expect("bootstrap B main at the shared row");

    let task = setup_accepted_task(&store, "/tmp/a-bound.git", "a-bound", &base_oid, &cand_oid);
    let refused = store
        .land_main_ref("b-bound", "main", Some(&base), &cand, Some(task), "cross")
        .expect_err("mission A's task must not advance b-bound's main");
    assert!(
        matches!(&refused, StoreError::Rejected(msg)
            if msg.contains("no accepted gate verdict") && msg.contains("b-bound")),
        "{refused:?}"
    );
    let b_main = store
        .list_refs(Some("b-bound"))
        .expect("b refs")
        .into_iter()
        .find(|row| row.kind == RefKind::Main)
        .expect("b main");
    assert_eq!(b_main.snapshot, base, "B's main stayed where it was");

    store
        .land_main_ref("a-bound", "main", Some(&base), &cand, Some(task), "own")
        .expect("the task lands on its own project");
}

/// Review probe (D1 round 3): B's own base and candidate rows, with mission
/// A's accepted task whose verdict names A's project. Every snapshot row here
/// is B's, so the round-2 project checks pass; only the verdict's project can
/// refuse the landing, and it must: no row changes, SQLSTATE 42501.
#[test]
fn land_main_ref_refuses_another_missions_accepted_task_on_the_same_rows() {
    let (store, _schema) = store("d6_land_cross_mission");
    let tree = sha256_of_hex("cc");
    let (base, base_oid) = (sha256_of_hex("30"), oid_of_hex("3a"));
    let (cand, cand_oid) = (sha256_of_hex("40"), oid_of_hex("4b"));
    store
        .record_snapshot(&base, &base_oid, &tree, &[], "b-bound", 100)
        .expect("B's base");
    store
        .record_snapshot(
            &cand,
            &cand_oid,
            &tree,
            std::slice::from_ref(&base),
            "b-bound",
            200,
        )
        .expect("B's candidate");
    store
        .land_main_ref("b-bound", "main", None, &base, None, "bootstrap B main")
        .expect("bootstrap B main");
    let before_seq = store.latest_ref_log_seq().expect("ref log seq");

    // Mission A's task names B's base and candidate; its gate's verdict
    // names mission A's project.
    let mission = store
        .mission_add(
            "D6 cross-mission landing test",
            &json!(["/tmp/a-bound.git"]),
            "human",
        )
        .expect("add mission A");
    store
        .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
        .expect("configure mission A");
    let task = store
        .task_assign(mission, "ephemeral", "w_a", "land A's work", "default")
        .expect("assign task");
    store.task_delivered(task, 1).expect("delivered");
    assert!(store.task_reported(task, "done").expect("reported"));
    store
        .integrator_record(&json!({
            "type": "task.gated",
            "id": task,
            "revision": 0,
            "verdict": "accepted",
            "base": base_oid,
            "candidate": cand_oid,
            "project": "a-bound",
        }))
        .expect("A's accepted verdict");

    let refused = store
        .land_main_ref("b-bound", "main", Some(&base), &cand, Some(task), "cross")
        .expect_err("mission A's task must not advance B's main");
    let StoreError::Rejected(message) = &refused else {
        panic!("the refusal is the SQL's (42501): {refused:?}");
    };
    assert!(message.contains("no accepted gate verdict"), "{message}");
    assert!(message.contains("b-bound"), "{message}");

    let b_main = store
        .list_refs(Some("b-bound"))
        .expect("b refs")
        .into_iter()
        .find(|row| row.kind == RefKind::Main)
        .expect("b main");
    assert_eq!(b_main.snapshot, base, "B's main stayed where it was");
    assert_eq!(
        store.latest_ref_log_seq().expect("ref log seq"),
        before_seq,
        "no ref log row was written"
    );
}

/// Review probe (P1-1/P1-3): the candidate row is shared content. Project B
/// (another spelling of A's source) imports A's pushed candidate before A's
/// own D6 advance records it, so the row names B. A's genuine task still
/// lands on A's main, by its verdict, and still never on B's (42501).
#[test]
fn a_candidate_another_project_recorded_first_lands_by_its_verdict() {
    let (store, _schema) = store("d6_land_shared_candidate");
    let tree = sha256_of_hex("dd");
    let (base, base_oid) = (sha256_of_hex("50"), oid_of_hex("5a"));
    let (cand, cand_oid) = (sha256_of_hex("60"), oid_of_hex("6b"));
    store
        .record_snapshot(&base, &base_oid, &tree, &[], "a-bound", 100)
        .expect("A's base");
    // B's fork imports the candidate first: the row names B.
    store
        .record_snapshot(
            &cand,
            &cand_oid,
            &tree,
            std::slice::from_ref(&base),
            "b-bound",
            200,
        )
        .expect("B records the candidate first");
    // A's own import of the same commit gets the canonical row back.
    assert_eq!(
        store
            .record_snapshot(
                &cand,
                &cand_oid,
                &tree,
                std::slice::from_ref(&base),
                "a-bound",
                201,
            )
            .expect("A records the same candidate"),
        cand
    );
    for project in ["a-bound", "b-bound"] {
        store
            .land_main_ref(project, "main", None, &base, None, "bootstrap")
            .expect("bootstrap main");
    }
    let task = setup_accepted_task(&store, "/tmp/a-bound.git", "a-bound", &base_oid, &cand_oid);
    assert!(store.task_landing_bound("a-bound", task).expect("bound"));
    assert!(!store.task_landing_bound("b-bound", task).expect("bound"));

    let refused = store
        .land_main_ref("b-bound", "main", Some(&base), &cand, Some(task), "cross")
        .expect_err("A's task never advances B's main");
    assert!(
        matches!(&refused, StoreError::Rejected(msg)
            if msg.contains("no accepted gate verdict") && msg.contains("b-bound")),
        "{refused:?}"
    );
    store
        .land_main_ref("a-bound", "main", Some(&base), &cand, Some(task), "own")
        .expect("A's task lands on A's main through B's row");
    let main_of = |project: &str| {
        store
            .list_refs(Some(project))
            .expect("refs")
            .into_iter()
            .find(|row| row.kind == RefKind::Main)
            .expect("main")
            .snapshot
    };
    assert_eq!(main_of("a-bound"), cand, "A's main landed");
    assert_eq!(main_of("b-bound"), base, "B's main stayed");
}

/// Review probe (P1-1): an accepted verdict's `project` is a mirror's path,
/// compared byte for byte when the landing advances that project's main. A
/// path holding credential-shaped text passes the control record's masking
/// unchanged, so its genuine acceptance lands.
#[test]
fn a_credential_shaped_project_path_survives_its_verdict_and_lands() {
    let (store, _schema) = store("d6_land_masked_project");
    let project = "/srv/PGPASSWORD=s3cret/.sources/ghp_abcdefghijklmnopqrstuvwxyz0123456789-0123456789abcdef.git";
    assert_ne!(
        spawn_core::redact::redact(project),
        project,
        "the path holds text the record's masking would rewrite"
    );
    let tree = sha256_of_hex("ee");
    let (base, base_oid) = (sha256_of_hex("70"), oid_of_hex("7a"));
    let (cand, cand_oid) = (sha256_of_hex("80"), oid_of_hex("8b"));
    store
        .record_snapshot(&base, &base_oid, &tree, &[], project, 100)
        .expect("base");
    store
        .record_snapshot(
            &cand,
            &cand_oid,
            &tree,
            std::slice::from_ref(&base),
            project,
            200,
        )
        .expect("candidate");
    store
        .land_main_ref(project, "main", None, &base, None, "bootstrap")
        .expect("bootstrap main");
    let task = setup_accepted_task(&store, "/tmp/masked.git", project, &base_oid, &cand_oid);
    assert!(
        store.task_landing_bound(project, task).expect("bound"),
        "the stored verdict names the project as written"
    );
    store
        .land_main_ref(project, "main", Some(&base), &cand, Some(task), "land")
        .expect("the genuine acceptance lands");
}

#[test]
fn retire_project_refs_allows_rebootstrap_while_preserving_main_gate_guard() {
    let (store, _schema) = store("d6_retire_project");
    let (s1, s2, s3) = record_three_snapshots(&store, "proj-rb");
    let other_snap = sha256_of_hex("99");
    store
        .record_snapshot(
            &other_snap,
            &oid_of_hex("99"),
            &sha256_of_hex("aa"),
            &[],
            "proj-keep",
            100,
        )
        .expect("other snapshot");
    store
        .land_main_ref("proj-keep", "main", None, &other_snap, None, "keep main")
        .expect("bootstrap other project");

    store
        .land_main_ref("proj-rb", "main", None, &s1, None, "initial cutover")
        .expect("bootstrap proj-rb main");
    store
        .cas_ref("proj-rb", "feat/a", RefKind::Branch, None, &s2, "branch")
        .expect("cas branch");
    store
        .cas_ref("proj-rb", "wip/a", RefKind::Wip, None, &s2, "wip")
        .expect("cas wip");
    store
        .cas_ref("proj-rb", "tags/v1", RefKind::Tag, None, &s1, "tag")
        .expect("cas tag");

    assert!(matches!(
        store.land_main_ref("proj-rb", "main", Some(&s1), &s2, None, "no task"),
        Err(StoreError::Rejected(_))
    ));
    assert!(store.retire_project_refs("   ", "rollback").is_err());

    let seq_before = store.latest_ref_log_seq().expect("seq before");
    let retired = store
        .retire_project_refs("proj-rb", "rollback to git")
        .expect("retire project refs");
    assert_eq!(retired, 4);
    assert!(store.list_refs(Some("proj-rb")).expect("empty").is_empty());
    assert_eq!(store.list_refs(Some("proj-keep")).expect("kept").len(), 1);
    for id in [&s1, &s2, &s3] {
        assert_eq!(
            store.get_snapshot(id).expect("snap").expect("exists").state,
            SnapshotState::Live
        );
    }

    let audit = store
        .list_ref_log_after(i64::try_from(seq_before).expect("seq fits i64"))
        .expect("audit log");
    assert_eq!(audit.len(), 4);
    assert!(
        audit
            .iter()
            .all(|row| row.project == "proj-rb" && row.reason == "rollback to git")
    );
    assert_eq!(
        store
            .retire_project_refs("proj-rb", "repeat")
            .expect("repeat"),
        0
    );

    // Re-cutover re-bootstraps `main` at the newer Git commit (`s2`) while
    // retaining full `spawn_ref_land_main` gate protection thereafter.
    store
        .land_main_ref("proj-rb", "main", None, &s2, None, "re-cutover")
        .expect("re-bootstrap main");
    assert!(matches!(
        store.land_main_ref("proj-rb", "main", None, &s3, None, "dup bootstrap"),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.land_main_ref(
            "proj-rb",
            "main",
            Some(&s2),
            &s3,
            None,
            "unapproved advance"
        ),
        Err(StoreError::Rejected(_))
    ));

    let task = setup_accepted_task(
        &store,
        "/tmp/proj-rb.git",
        "proj-rb",
        &oid_of_hex("22"),
        &oid_of_hex("33"),
    );
    store
        .land_main_ref("proj-rb", "main", Some(&s2), &s3, Some(task), "gated land")
        .expect("gated advance succeeds after re-cutover");
}

#[test]
fn mark_snapshots_collected_skips_referenced_snapshots_and_forbids_reuse() {
    let (store, _schema) = store("d6_collect");
    let tree = sha256_of_hex("cc");
    let live_snap = sha256_of_hex("a1");
    let unref_snap = sha256_of_hex("a2");

    store
        .record_snapshot(&live_snap, &oid_of_hex("a1"), &tree, &[], "proj-gc", 10)
        .expect("live_snap");
    store
        .record_snapshot(&unref_snap, &oid_of_hex("a2"), &tree, &[], "proj-gc", 20)
        .expect("unref_snap");
    store
        .cas_ref(
            "proj-gc",
            "branch/live",
            RefKind::Branch,
            None,
            &live_snap,
            "pin via ref",
        )
        .expect("create ref");

    // Passing both IDs collects only the unreferenced snapshot.
    let marked = store
        .mark_snapshots_collected(&[live_snap.clone(), unref_snap.clone()])
        .expect("mark_snapshots_collected");
    assert_eq!(marked, 1);

    assert_eq!(
        store
            .get_snapshot(&live_snap)
            .expect("get live")
            .expect("exists")
            .state,
        SnapshotState::Live
    );
    assert_eq!(
        store
            .get_snapshot(&unref_snap)
            .expect("get collected")
            .expect("exists")
            .state,
        SnapshotState::Collected
    );

    // Repeating is a no-op (returns 0).
    let again = store
        .mark_snapshots_collected(&[live_snap.clone(), unref_snap.clone()])
        .expect("mark again");
    assert_eq!(again, 0);

    // Pointing a ref to a collected snapshot is refused.
    let err = store
        .cas_ref(
            "proj-gc",
            "branch/revive",
            RefKind::Branch,
            None,
            &unref_snap,
            "revive collected",
        )
        .expect_err("cannot point ref at collected snapshot");
    assert!(matches!(err, StoreError::Backend(ref msg) if msg.contains("55000")));
}

#[test]
fn restricted_roles_and_database_identity_obey_least_privilege() {
    let (store, schema) = store("d6_roles");
    let snap = sha256_of_hex("f1");
    let oid = oid_of_hex("f1");
    let tree = sha256_of_hex("f2");
    store
        .record_snapshot(&snap, &oid, &tree, &[], "proj-r", 1)
        .expect("record");
    store
        .cas_ref("proj-r", "branch/r", RefKind::Branch, None, &snap, "init")
        .expect("cas_ref");

    let ident = store.database_identity().expect("database_identity");
    assert!(!ident.db_system_id.trim().is_empty());
    assert!(ident.db_oid > 0);
    assert_eq!(ident.schema_name, schema.as_ref());

    // Reader and supervisor may SELECT all three tables; neither may mutate or call writers.
    for role in ["spawn_reader", "spawn_supervisor"] {
        let mut conn = as_login(&schema, role);
        let snap_count: i64 = conn
            .query_one("select count(*) from spawn_snapshots", &[])
            .expect("select spawn_snapshots")
            .get(0);
        let ref_count: i64 = conn
            .query_one("select count(*) from spawn_refs", &[])
            .expect("select spawn_refs")
            .get(0);
        let log_count: i64 = conn
            .query_one("select count(*) from spawn_ref_log", &[])
            .expect("select spawn_ref_log")
            .get(0);
        assert_eq!((snap_count, ref_count, log_count), (1, 1, 1));

        for sql in [
            "select spawn_snapshot_record($1, $2, $3, '{}'::text[], 'p', 1)",
            "select spawn_ref_cas('p', 'b', 'branch', null, $1, 'r')",
            "select spawn_ref_land_main('p', 'main', null, $1, null, 'r')",
            "select spawn_ref_retire_project('p', 'rollback')",
            "select spawn_snapshot_mark_collected(array[$1])",
        ] {
            let err = match sql {
                s if s.contains("spawn_snapshot_record") => {
                    conn.query_one(s, &[&sha256_of_hex("f3"), &oid_of_hex("f3"), &tree])
                }
                s if s.contains("spawn_ref_retire_project") => conn.query_one(s, &[]),
                _ => conn.query_one(sql, &[&snap]),
            }
            .expect_err("restricted login must not execute owner writer");
            assert_eq!(
                err.as_db_error().map(|db| db.code().code()),
                Some("42501"),
                "{role} calling {sql}"
            );
        }
    }

    // Human and node gateway logins have zero access to the three tables and writers.
    for role in ["spawn_human", "spawn_node_gateway"] {
        let mut conn = as_login(&schema, role);
        for table in ["spawn_snapshots", "spawn_refs", "spawn_ref_log"] {
            let err = conn
                .query_one(&format!("select count(*) from {table}"), &[])
                .expect_err("human/node_gateway must not select D6 tables");
            assert_eq!(
                err.as_db_error().map(|db| db.code().code()),
                Some("42501"),
                "{role} selecting {table}"
            );
        }
        let err = conn
            .query_one(
                "select spawn_ref_cas('p', 'b', 'branch', null, $1, 'r')",
                &[&snap],
            )
            .expect_err("human/node_gateway must not execute owner writer");
        assert_eq!(err.as_db_error().map(|db| db.code().code()), Some("42501"));
        let err = conn
            .query_one("select spawn_ref_retire_project('p', 'rollback')", &[])
            .expect_err("human/node_gateway must not retire refs");
        assert_eq!(err.as_db_error().map(|db| db.code().code()), Some("42501"));
    }
}

#[test]
fn list_d6_projects_unions_snapshot_and_ref_projects_in_order() {
    let (store, _schema) = store("d6_list_projects");
    let snapshot_only = sha256_of_hex("a1");
    let ref_storage = sha256_of_hex("a2");
    let tree = sha256_of_hex("b1");
    store
        .record_snapshot(
            &snapshot_only,
            &oid_of_hex("c1"),
            &tree,
            &[],
            "proj-snapshot-only",
            100,
        )
        .expect("record snapshot-only project");
    store
        .record_snapshot(
            &ref_storage,
            &oid_of_hex("c2"),
            &tree,
            &[],
            "proj-ref-storage",
            101,
        )
        .expect("record ref storage snapshot");
    store
        .cas_ref(
            "proj-ref-only",
            "feat/list-projects",
            RefKind::Branch,
            None,
            &ref_storage,
            "list projects regression",
        )
        .expect("publish cross-project ref under its own project");

    assert_eq!(
        store.list_d6_projects().expect("list D6 projects"),
        vec![
            "proj-ref-only".to_string(),
            "proj-ref-storage".to_string(),
            "proj-snapshot-only".to_string(),
        ]
    );
}

/// Fixed graph for the batch-walk / recursive-CTE tests:
///
/// ```text
/// chain:   c2 -> c1 -> c0 -> dangling (well-formed digest, no row)
/// diamond: dm -> d1 -> d0
///                 \-> d2 -> d0
/// cycle:   x <-> y
/// alone:   u (no parents)
/// ```
struct WalkGraph {
    c0: String,
    c1: String,
    c2: String,
    dangling: String,
    d0: String,
    d1: String,
    d2: String,
    dm: String,
    x: String,
    y: String,
    u: String,
    tree: String,
}

fn walk_id(label: &str) -> String {
    sha256_of_hex(label)
}

fn walk_oid(label: &str) -> String {
    oid_of_hex(label)
}

fn record_walk_graph(store: &PostgresStore) -> WalkGraph {
    let graph = WalkGraph {
        c0: walk_id("20"),
        c1: walk_id("21"),
        c2: walk_id("22"),
        dangling: walk_id("2f"),
        d0: walk_id("30"),
        d1: walk_id("31"),
        d2: walk_id("32"),
        dm: walk_id("33"),
        x: walk_id("40"),
        y: walk_id("41"),
        u: walk_id("50"),
        tree: sha256_of_hex("77"),
    };
    let record = |id: &str, label: &str, parents: &[&str], at_ms: i64| {
        let parents = parents.iter().map(|p| walk_id(p)).collect::<Vec<_>>();
        store
            .record_snapshot(
                id,
                &walk_oid(label),
                &graph.tree,
                &parents,
                "proj-walk",
                at_ms,
            )
            .expect("record graph snapshot");
    };
    record(&graph.c0, "20", &["2f"], 1_000);
    record(&graph.c1, "21", &["20"], 1_001);
    record(&graph.c2, "22", &["21"], 1_002);
    record(&graph.d0, "30", &[], 1_010);
    record(&graph.d1, "31", &["30"], 1_011);
    record(&graph.d2, "32", &["30"], 1_012);
    record(&graph.dm, "33", &["31", "32"], 1_013);
    record(&graph.x, "40", &["41"], 1_020);
    record(&graph.y, "41", &["40"], 1_021);
    record(&graph.u, "50", &[], 1_030);
    graph
}

fn row_id_set(rows: Vec<spawn_postgres::SnapshotRow>) -> BTreeSet<String> {
    rows.into_iter().map(|row| row.id).collect()
}

fn string_id_set(ids: Vec<String>) -> BTreeSet<String> {
    ids.into_iter().collect()
}

#[test]
fn snapshots_by_ids_batches_empty_partial_and_full_hits() {
    let (store, _schema) = store("d6_batch_ids");
    let graph = record_walk_graph(&store);

    // An empty slice costs no query and returns no rows.
    assert!(
        store.snapshots_by_ids(&[]).expect("empty batch").is_empty(),
        "empty id batch must be empty"
    );

    // Partial hit: two recorded ids plus one well-formed but absent digest.
    let absent = sha256_of_hex("99");
    let partial = store
        .snapshots_by_ids(&[graph.c2.clone(), graph.u.clone(), absent])
        .expect("partial batch");
    assert_eq!(partial.len(), 2);
    assert_eq!(
        row_id_set(partial),
        BTreeSet::from([graph.c2.clone(), graph.u.clone()])
    );

    // Full hit: every recorded row in the graph comes back in one statement.
    let all_ids = vec![
        graph.c0.clone(),
        graph.c1.clone(),
        graph.c2.clone(),
        graph.d0.clone(),
        graph.d1.clone(),
        graph.d2.clone(),
        graph.dm.clone(),
        graph.x.clone(),
        graph.y.clone(),
        graph.u.clone(),
    ];
    let all = store.snapshots_by_ids(&all_ids).expect("full batch");
    assert_eq!(all.len(), 10);
    assert_eq!(row_id_set(all), BTreeSet::from_iter(all_ids));

    // Columns round-trip through the batch mapping, including the dangling
    // parent array and the default `live` state.
    let c0 = store
        .snapshots_by_ids(std::slice::from_ref(&graph.c0))
        .expect("one id")
        .pop()
        .expect("c0 row present");
    assert_eq!(c0.git_oid, walk_oid("20"));
    assert_eq!(c0.tree, graph.tree);
    assert_eq!(c0.parents, vec![graph.dangling.clone()]);
    assert_eq!(c0.project, "proj-walk");
    assert_eq!(c0.created_at_ms, 1_000);
    assert_eq!(c0.state, SnapshotState::Live);
}

#[test]
fn snapshot_reaches_walks_chain_diamond_cycle_and_dangling() {
    let (store, _schema) = store("d6_reaches_cte");
    let graph = record_walk_graph(&store);

    // Empty root set is always false.
    assert!(
        !store.snapshot_reaches(&[], &graph.c0).expect("empty roots"),
        "no roots cannot reach anything"
    );

    // A root equal to the target is true without a walk.
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.c2), &graph.c2)
            .expect("root equals target"),
        "root==target must be true"
    );

    // Linear chain, including the row-less dangling parent digest.
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.c2), &graph.c1)
            .expect("c2 reaches c1"),
        "one hop"
    );
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.c2), &graph.c0)
            .expect("c2 reaches c0"),
        "two hops"
    );
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.c2), &graph.dangling)
            .expect("c2 reaches dangling"),
        "dangling parent digest is in the walk"
    );
    assert!(
        !store
            .snapshot_reaches(std::slice::from_ref(&graph.c2), &graph.u)
            .expect("chain misses u"),
        "unrelated component is not reachable"
    );

    // Diamond merge: the shared base is reachable through either branch.
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.dm), &graph.d0)
            .expect("dm reaches d0"),
        "diamond base reachable"
    );
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.dm), &graph.d1)
            .expect("dm reaches d1")
    );
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.dm), &graph.d2)
            .expect("dm reaches d2")
    );
    assert!(
        !store
            .snapshot_reaches(std::slice::from_ref(&graph.dm), &graph.c0)
            .expect("diamond misses chain"),
        "separate components do not connect"
    );

    // A cycle terminates because the CTE uses UNION (dedup), not UNION ALL.
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.x), &graph.y)
            .expect("x reaches y in cycle"),
        "cycle edge x->y"
    );
    assert!(
        store
            .snapshot_reaches(std::slice::from_ref(&graph.y), &graph.x)
            .expect("y reaches x in cycle"),
        "cycle edge y->x"
    );
    assert!(
        !store
            .snapshot_reaches(std::slice::from_ref(&graph.x), &graph.u)
            .expect("cycle misses u"),
        "cycle component stays separate"
    );

    // Multiple roots: the union of closures is searched.
    assert!(
        store
            .snapshot_reaches(&[graph.u.clone(), graph.c2.clone()], &graph.dangling)
            .expect("multi-root reaches dangling"),
        "any root may carry the path"
    );
    assert!(
        !store
            .snapshot_reaches(&[graph.u.clone(), graph.dm.clone()], &graph.c2)
            .expect("multi-root miss"),
        "union of unrelated roots still misses"
    );

    // A well-formed target that was never recorded is not in the walk.
    let nowhere = sha256_of_hex("9a");
    assert!(
        !store
            .snapshot_reaches(std::slice::from_ref(&graph.c2), &nowhere)
            .expect("nowhere target"),
        "unrecorded target is false"
    );
}

#[test]
#[allow(clippy::too_many_lines)] // one closure/dangling matrix, asserted case by case
fn reachable_closures_include_dangling_ids_but_rows_omit_them() {
    let (store, _schema) = store("d6_closure_cte");
    let graph = record_walk_graph(&store);

    assert!(
        store
            .reachable_snapshots(&[])
            .expect("empty id closure")
            .is_empty(),
        "empty roots yield no ids"
    );
    assert!(
        store
            .reachable_snapshot_rows(&[])
            .expect("empty row closure")
            .is_empty(),
        "empty roots yield no rows"
    );

    // The id closure of the chain contains the dangling digest; the row
    // closure joins back to the table and therefore omits it.
    let chain_ids = string_id_set(
        store
            .reachable_snapshots(std::slice::from_ref(&graph.c2))
            .expect("chain id closure"),
    );
    assert_eq!(
        chain_ids,
        BTreeSet::from([
            graph.c2.clone(),
            graph.c1.clone(),
            graph.c0.clone(),
            graph.dangling.clone(),
        ])
    );

    let chain_rows = store
        .reachable_snapshot_rows(std::slice::from_ref(&graph.c2))
        .expect("chain row closure");
    assert_eq!(
        row_id_set(chain_rows.clone()),
        BTreeSet::from([graph.c2.clone(), graph.c1.clone(), graph.c0.clone()])
    );
    let c0 = chain_rows
        .into_iter()
        .find(|row| row.id == graph.c0)
        .expect("c0 row in closure");
    assert_eq!(c0.parents, vec![graph.dangling.clone()]);
    assert_eq!(c0.state, SnapshotState::Live);

    // Diamond closure is exactly the four recorded diamond nodes (UNION
    // dedups the shared d0 reached via both branches).
    let diamond_ids = string_id_set(
        store
            .reachable_snapshots(std::slice::from_ref(&graph.dm))
            .expect("diamond id closure"),
    );
    assert_eq!(
        diamond_ids,
        BTreeSet::from([
            graph.dm.clone(),
            graph.d1.clone(),
            graph.d2.clone(),
            graph.d0.clone(),
        ])
    );
    let diamond_rows = store
        .reachable_snapshot_rows(std::slice::from_ref(&graph.dm))
        .expect("diamond row closure");
    assert_eq!(diamond_rows.len(), 4);

    // Cycle closure is exactly the two cycle nodes and the query returns.
    let cycle_ids = string_id_set(
        store
            .reachable_snapshots(std::slice::from_ref(&graph.x))
            .expect("cycle id closure"),
    );
    assert_eq!(
        cycle_ids,
        BTreeSet::from([graph.x.clone(), graph.y.clone()])
    );
    let cycle_rows = store
        .reachable_snapshot_rows(std::slice::from_ref(&graph.y))
        .expect("cycle row closure");
    assert_eq!(
        row_id_set(cycle_rows),
        BTreeSet::from([graph.x.clone(), graph.y.clone()])
    );

    // Union of all four tips reaches all ten recorded rows plus the single
    // row-less dangling parent.
    let tips = vec![
        graph.c2.clone(),
        graph.dm.clone(),
        graph.x.clone(),
        graph.u.clone(),
    ];
    let all_rows = store
        .reachable_snapshot_rows(&tips)
        .expect("all row closure");
    assert_eq!(all_rows.len(), 10);
    let all_ids = string_id_set(store.reachable_snapshots(&tips).expect("all id closure"));
    let mut expected_ids = BTreeSet::from_iter([
        graph.c0.clone(),
        graph.c1.clone(),
        graph.c2.clone(),
        graph.d0.clone(),
        graph.d1.clone(),
        graph.d2.clone(),
        graph.dm.clone(),
        graph.x.clone(),
        graph.y.clone(),
        graph.u.clone(),
    ]);
    expected_ids.insert(graph.dangling.clone());
    assert_eq!(all_ids, expected_ids);
}
