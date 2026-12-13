//! Decisions, sealed reports and the coordination folds on a real
//! PostgreSQL (`SPAWN_TEST_DATABASE_URL`): decisions in force form a chain;
//! a report sealed with its handoff reads back as its packet beside a prose
//! one; `spawn_control_refold()` rebuilds the `coord_*` tables exactly; and
//! a replay checkpoint of any prefix of the real stream, resumed with the
//! tail `control_record_stream_after` reads, is the whole replay, and never
//! resumes another database's stream.

use std::collections::BTreeSet;

use postgres::Client;
use serde_json::json;
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{
    Canonical, ContractSplitRef, DecisionRecord, HandoffPacket, Sha256, SplitEdge, Subject,
    Supersedes, TaskContract, Text,
};
use spawn_core::port::StoreError;
use spawn_postgres::{PostgresStore, SplitChildSpec};

mod common;
use common::coord::{PACKET, contract, lease, refusal, text};
use common::{admin, store};
use spawn_core::control::{
    ControlRecord, ReplayCheckpointError, ReplayState, ReportBody, replay_task_episodes,
};

const SOURCE: &str = "/tmp/spawn-coord-repo";

fn mission(store: &PostgresStore) -> i64 {
    store
        .mission_add("coordination", &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission")
}

fn task(store: &PostgresStore, mission: i64, brief: &str) -> i64 {
    store
        .task_assign(mission, "ephemeral", "w", brief, "default")
        .expect("a task")
}

fn decision(about: Subject, said: &str, supersedes: Supersedes) -> DecisionRecord {
    DecisionRecord {
        about,
        text: Text::new(said).expect("a decision's text"),
        supersedes,
    }
}

/// The SQLSTATE `spawn_decision_record` refuses `decision` with.
fn refused(client: &mut Client, decision: &DecisionRecord) -> String {
    let error = client
        .query_one("select spawn_decision_record($1)", &[&text(decision)])
        .expect_err("refused");
    refusal(&error).0
}

/// The golden packet, sealed for `task`.
fn packet(task: i64) -> HandoffPacket {
    let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
    packet.task = task;
    packet
}

/// A mission's worth of coordination: contracts and a revision, a closed
/// lease holder, a chain of decisions and a sealed report.
fn drive(store: &PostgresStore) -> i64 {
    let m = mission(store);
    let [kept, closed, sealed] = ["kept", "closed", "sealed"].map(|brief| task(store, m, brief));
    store
        .task_contract(&contract(kept, m, SOURCE, 1, &[lease("src/a/", Exclusive)]))
        .expect("kept, revision 1");
    store
        .task_contract(&contract(
            kept,
            m,
            SOURCE,
            2,
            &[
                lease("src/a/", Exclusive),
                lease("docs/registry.json", Shared),
            ],
        ))
        .expect("kept, revision 2");
    store
        .task_contract(&contract(
            closed,
            m,
            SOURCE,
            1,
            &[lease("src/b/", Exclusive)],
        ))
        .expect("closed, revision 1");
    store.task_cancel(closed).expect("cancel");
    let sealed_under = contract(sealed, m, SOURCE, 1, &[lease("docs/registry.json", Shared)]);
    store
        .task_contract(&sealed_under)
        .expect("sealed, revision 1");
    let first = decision(
        Subject::Mission { id: m },
        "Keep the quote.",
        Supersedes::Nothing {},
    );
    store.decision_record(&first).expect("first decision");
    let second = Supersedes::Decision {
        digest: first.digest().expect("a digest"),
    };
    store
        .decision_record(&decision(Subject::Mission { id: m }, "Drop it.", second))
        .expect("second decision");
    store
        .decision_record(&decision(
            Subject::Fleet {},
            "One host.",
            Supersedes::Nothing {},
        ))
        .expect("a fleet decision");
    store.task_delivered(sealed, 1).expect("deliver");
    // Sealed under its latest contract, as `spawn_task_reported` requires.
    let mut handoff = packet(sealed);
    handoff.contract = sealed_under.digest().expect("a digest");
    assert!(store.task_reported_handoff(&handoff).expect("report"));
    m
}

const SNAPSHOT: [&str; 3] = [
    "select to_jsonb(t)::text from coord_contracts t order by t.task, t.revision",
    "select to_jsonb(t)::text from coord_leases t order by t.task, t.kind, t.path",
    "select to_jsonb(t)::text from coord_decisions t order by t.digest",
];

fn snapshot(client: &mut Client) -> Vec<Vec<String>> {
    SNAPSHOT
        .iter()
        .map(|query| {
            client
                .query(*query, &[])
                .expect("a coord table")
                .iter()
                .map(|row| row.get(0))
                .collect()
        })
        .collect()
}

#[test]
fn decisions_in_force_form_a_chain_and_each_is_recorded_once() {
    let (store, schema) = store("coord_decisions");
    let m = mission(&store);
    let first = decision(
        Subject::Mission { id: m },
        "Keep the quote.",
        Supersedes::Nothing {},
    );
    let event = store.decision_record(&first).expect("first");
    assert_eq!(store.decision_record(&first).expect("again"), event);
    let first_digest = first.digest().expect("a digest");
    let second = decision(
        Subject::Mission { id: m },
        "Drop the quote.",
        Supersedes::Decision {
            digest: first_digest,
        },
    );
    store.decision_record(&second).expect("second");
    let mut client = admin(&schema);
    let rows: Vec<(String, Option<String>)> = client
        .query(
            "select digest, superseded_by from coord_decisions order by event",
            &[],
        )
        .expect("decisions")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let second_digest = second.digest().expect("a digest").to_string();
    assert_eq!(
        rows,
        [
            (first_digest.to_string(), Some(second_digest.clone())),
            (second_digest, None),
        ]
    );
    let fork = decision(
        Subject::Mission { id: m },
        "Keep it after all.",
        Supersedes::Decision {
            digest: first_digest,
        },
    );
    assert_eq!(refused(&mut client, &fork), "23505", "no fork in the chain");
    let dangling = Supersedes::Decision {
        digest: Sha256::of(b"never recorded"),
    };
    assert_eq!(
        refused(&mut client, &decision(Subject::Fleet {}, "x", dangling)),
        "22023"
    );
    let nowhere = decision(Subject::Task { id: 999_999 }, "y", Supersedes::Nothing {});
    assert_eq!(refused(&mut client, &nowhere), "22023");
}

#[test]
fn a_sealed_report_reads_back_as_its_packet_beside_a_prose_one() {
    let (store, schema) = store("coord_reports");
    let m = mission(&store);
    let [sealed, prose, forged] = ["sealed", "prose", "forged"].map(|brief| task(&store, m, brief));
    for (task, command) in [(sealed, 1), (prose, 2), (forged, 3)] {
        store.task_delivered(task, command).expect("deliver");
    }
    let handoff = packet(sealed);
    assert!(store.task_reported_handoff(&handoff).expect("sealed"));
    let commit = "c".repeat(40);
    assert!(
        store
            .task_reported_with(prose, "plain prose", Some(commit.as_str()))
            .expect("prose")
    );
    let (records, _) = store.control_record_stream(true).expect("a strict stream");
    let report = |task: i64| {
        records
            .iter()
            .find_map(|(_, _, record)| match record {
                ControlRecord::TaskReported(read) if read.id == task => Some(read.clone()),
                _ => None,
            })
            .expect("the report")
    };
    let sealed_report = report(sealed);
    assert_eq!(
        sealed_report.body().expect("a body"),
        ReportBody::Packet {
            handoff: &handoff,
            digest: handoff.digest().expect("a digest"),
        }
    );
    assert_eq!(sealed_report.report, handoff.summary.as_str());
    assert_eq!(report(prose).body().expect("a body"), ReportBody::Prose);
    let mut client = admin(&schema);
    let stored: String = client
        .query_one("select report from mission_tasks where id = $1", &[&sealed])
        .expect("the task")
        .get(0);
    assert_eq!(stored, handoff.summary.as_str());
    let forgery = packet(forged);
    let value = serde_json::to_value(&forgery).expect("json");
    let digest = forgery.digest().expect("a digest").to_string();
    let call = "select spawn_task_reported($1, $2, $3, $4, $5)";
    for (summary, digest) in [
        ("another summary", Some(&digest)),
        (forgery.summary.as_str(), None),
    ] {
        let error = client
            .query_one(
                call,
                &[&forged, &summary, &forgery.commit.as_str(), &value, &digest],
            )
            .expect_err("refused");
        assert_eq!(refusal(&error).0, "22023");
    }
}

#[test]
fn refold_rebuilds_the_coord_tables_and_checkpoints_resume_the_real_stream() {
    let (store, schema) = store("coord_refold");
    drive(&store);
    let mut client = admin(&schema);
    let before = snapshot(&mut client);
    assert!(before.iter().all(|table| !table.is_empty()), "{before:?}");
    assert_eq!(before[0].len(), 4, "every revision is kept");
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(snapshot(&mut client), before);

    let (records, meta) = store.control_record_stream(true).expect("a strict stream");
    assert_eq!(meta["warnings"], json!(0));
    let (all, _) = store
        .control_record_stream_after(true, None)
        .expect("from no cursor");
    assert_eq!(all, records);
    let whole = replay_task_episodes(&records);
    assert_eq!(whole.len(), 3);
    // The stream is this database's control session: its schema names it.
    let stream = format!("{}/session_control", &*schema);
    for k in 0..=records.len() {
        let mut prefix = ReplayState::default();
        prefix.apply_all(&records[..k]);
        let (through, bytes) = prefix.checkpoint(&stream);
        let (tail, _) = store
            .control_record_stream_after(true, Some(through))
            .expect("the tail");
        assert_eq!(tail, records[k..], "prefix {k}");
        let resumed = ReplayState::resume(&stream, &bytes, &tail).expect("resume");
        assert_eq!(resumed.into_episodes(), whole, "prefix {k}");
    }
    // Another database's stream, resumed from this one's checkpoint.
    let (other, _other_schema) = common::store("coord_refold_other");
    drive(&other);
    let (through, bytes) = ReplayState::default().checkpoint(&stream);
    let (tail, _) = other
        .control_record_stream_after(true, Some(through))
        .expect("the other stream");
    let elsewhere = "another-database/session_control";
    assert_eq!(
        ReplayState::resume(elsewhere, &bytes, &tail),
        Err(ReplayCheckpointError::WrongStream {
            expected: elsewhere.to_string(),
            actual: stream,
        })
    );
}

#[test]
fn chain_bundle_upsert_read_refold_and_reader_permissions() {
    let (store, schema) = store("coord_chain_bundles");
    let m = mission(&store);
    let task_id = task(&store, m, "bundle persistence");

    assert_eq!(
        store.get_chain_bundle(task_id).expect("missing bundle"),
        None
    );

    let digest1 = Sha256::of(b"bundle-v1").to_string();
    let v1 = json!({"v": 1, "task": task_id});
    store
        .save_chain_bundle(task_id, &digest1, &v1)
        .expect("save v1");
    assert_eq!(
        store.get_chain_bundle(task_id).expect("read v1"),
        Some((digest1, v1))
    );

    let digest2 = Sha256::of(b"bundle-v2").to_string();
    let v2 = json!({"v": 2, "task": task_id});
    store
        .save_chain_bundle(task_id, &digest2, &v2)
        .expect("upsert v2");
    assert_eq!(
        store.get_chain_bundle(task_id).expect("read v2"),
        Some((digest2.clone(), v2.clone()))
    );

    // Invalid chain_digest format is rejected by the SQL CHECK constraint.
    assert!(
        store
            .save_chain_bundle(task_id, "not-a-sha256", &v2)
            .is_err(),
        "invalid chain_digest must be rejected"
    );

    // Read-only `spawn_reader` role can SELECT coord_chain_bundles but cannot write.
    let reader_url =
        spawn_postgres::role_url_with_passfile(&common::schema_url(&schema), "spawn_reader", None)
            .expect("reader url");
    let reader_store = PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("connect reader");
    assert_eq!(
        reader_store
            .get_chain_bundle(task_id)
            .expect("reader select"),
        Some((digest2, v2))
    );
    assert!(
        reader_store
            .save_chain_bundle(
                task_id,
                &Sha256::of(b"forged").to_string(),
                &json!({"forged": true})
            )
            .is_err(),
        "reader must not write coord_chain_bundles"
    );
    drop(reader_store);

    // `spawn_control_refold()` clears `coord_chain_bundles` alongside `coord_contracts`.
    let mut client = admin(&schema);
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(
        store.get_chain_bundle(task_id).expect("cleared by refold"),
        None
    );
}

#[test]
fn split_edge_save_idempotency_conflict_reader_and_refold() {
    let (store, schema) = store("coord_splits_basic");
    let m = mission(&store);
    let p_task = task(&store, m, "split edge parent");
    let c1_task = task(&store, m, "child one");
    let c2_task = task(&store, m, "child two");

    let parent_c = contract(p_task, m, SOURCE, 1, &[lease("src/", Exclusive)]);
    let parent_digest = parent_c.digest().expect("parent digest");
    let c1_digest = contract(c1_task, m, SOURCE, 1, &[lease("src/a.rs", Exclusive)])
        .digest()
        .expect("c1 digest");
    let c2_digest = contract(c2_task, m, SOURCE, 1, &[lease("src/b.rs", Exclusive)])
        .digest()
        .expect("c2 digest");

    assert_eq!(
        store
            .get_split_edge_by_parent(&parent_digest)
            .expect("missing edge"),
        None
    );

    let edge = SplitEdge {
        parent_contract: parent_digest,
        parent_depth: 0,
        parent_budget: 100,
        children: vec![c1_digest, c2_digest],
        child_budgets: vec![40, 60],
    };
    store
        .save_split_edge(p_task, m, &edge)
        .expect("save split edge");
    assert_eq!(
        store
            .get_split_edge_by_parent(&parent_digest)
            .expect("read edge"),
        Some(edge.clone())
    );

    // Byte-identical save is idempotent.
    store
        .save_split_edge(p_task, m, &edge)
        .expect("byte-identical save is idempotent");

    // Conflicting overwrite for the same parent_contract fails closed as Rejected.
    let conflicting = SplitEdge {
        child_budgets: vec![50, 50],
        ..edge.clone()
    };
    assert!(matches!(
        store.save_split_edge(p_task, m, &conflicting),
        Err(StoreError::Rejected(_))
    ));

    // Read-only `spawn_reader` role can SELECT coord_splits via store methods,
    // and cannot write coord_splits.
    let reader_url =
        spawn_postgres::role_url_with_passfile(&common::schema_url(&schema), "spawn_reader", None)
            .expect("reader url");
    let reader_store = PostgresStore::connect_with_options(
        &reader_url,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("connect reader");
    assert_eq!(
        reader_store
            .get_split_edge_by_parent(&parent_digest)
            .expect("reader reads coord_splits"),
        Some(edge)
    );
    let mut reader_raw = common::as_login(&schema, "spawn_reader");
    let write_err = reader_raw
        .execute(
            "insert into coord_splits (parent_contract, parent_task, mission, parent_depth, \
             parent_budget, children, child_budgets, split_edge, at_ms) \
             values ('sha256:' || repeat('a', 64), $1, $2, 0, 10, array['sha256:' || repeat('b', 64)], \
             array[10]::bigint[], '{}'::jsonb, 1)",
            &[&p_task, &m],
        )
        .expect_err("reader cannot insert coord_splits");
    assert_eq!(refusal(&write_err).0, "42501");
    drop(reader_raw);
    drop(reader_store);

    // `spawn_control_refold()` clears `coord_splits`.
    let mut client = admin(&schema);
    client
        .batch_execute("select spawn_control_refold()")
        .expect("refold");
    assert_eq!(
        store
            .get_split_edge_by_parent(&parent_digest)
            .expect("cleared by refold"),
        None
    );
}

fn split_child_spec(
    parent: &TaskContract,
    worker: &str,
    path: &str,
    budget: u64,
) -> SplitChildSpec {
    SplitChildSpec {
        worker: worker.to_string(),
        brief: format!("deliver {path}"),
        model: "default".to_string(),
        goal: Text::new(format!("work on {path}")).expect("goal"),
        non_goals: Vec::new(),
        leases: BTreeSet::from([lease(path, Exclusive)]),
        invariants: parent.invariants.clone(),
        acceptance: parent.acceptance.clone(),
        context: parent.context.clone(),
        budget,
    }
}

fn assert_split_provenance(
    store: &PostgresStore,
    query: &[Sha256],
    expected_edges: &[SplitEdge],
    expected_contracts: &[Sha256],
) {
    let (contracts, edges) = store
        .get_split_provenance_for_contracts(query)
        .expect("split provenance");
    assert_eq!(edges, expected_edges);
    let actual: BTreeSet<Sha256> = contracts.iter().map(|c| c.digest().expect("d")).collect();
    let expected: BTreeSet<Sha256> = expected_contracts.iter().copied().collect();
    assert_eq!(actual, expected);
}

#[test]
fn task_split_contracted_atomic_multi_depth_and_provenance_walk() {
    let (store, schema) = store("coord_split_txn");
    let m = mission(&store);
    let root_task = task(&store, m, "root task");
    let root_contract = contract(root_task, m, SOURCE, 1, &[lease("src/", Exclusive)]);
    store.task_contract(&root_contract).expect("root contract");
    let root_digest = root_contract.digest().expect("root digest");
    assert_eq!(
        store
            .get_contract_by_digest(&root_digest)
            .expect("by digest"),
        Some(root_contract.clone())
    );

    let c_specs = [
        split_child_spec(&root_contract, "c1", "src/sub/", 60),
        split_child_spec(&root_contract, "c2", "src/leaf.rs", 40),
    ];
    let split_0 = store
        .task_split_contracted(root_task, 100, &c_specs)
        .expect("depth-0 split");
    assert_eq!(
        (
            split_0.parent_task,
            split_0.parent_contract,
            split_0.children.len()
        ),
        (root_task, root_digest, 2)
    );

    let mut client = admin(&schema);
    let p_state: String = client
        .query_one(
            "select state from mission_tasks where id = $1",
            &[&root_task],
        )
        .expect("state")
        .get(0);
    let p_leases: i64 = client
        .query_one(
            "select count(*) from coord_leases where task = $1",
            &[&root_task],
        )
        .expect("leases")
        .get(0);
    assert_eq!((p_state.as_str(), p_leases), ("cancelled", 0));

    let dup = [split_child_spec(&root_contract, "dup", "src/x.rs", 10)];
    assert!(matches!(
        store.task_split_contracted(root_task, 100, &dup),
        Err(StoreError::Rejected(_))
    ));

    let (c1, c2) = (&split_0.children[0], &split_0.children[1]);
    assert_eq!(
        c1.contract.split_from,
        Some(ContractSplitRef {
            parent_contract: root_digest,
            parent_depth: 0,
            parent_budget: 100,
            allocated_budget: 60,
        })
    );
    assert_eq!(
        store
            .get_split_edge_by_parent(&root_digest)
            .expect("edge 0"),
        Some(split_0.split_edge.clone())
    );

    let over = [split_child_spec(&root_contract, "g", "src/sub/a.rs", 10)];
    assert!(matches!(
        store.task_split_contracted(c1.task, 61, &over),
        Err(StoreError::Rejected(_))
    ));
    let g_specs = [
        split_child_spec(&root_contract, "g1", "src/sub/a.rs", 25),
        split_child_spec(&root_contract, "g2", "src/sub/b.rs", 35),
    ];
    let split_1 = store
        .task_split_contracted(c1.task, 60, &g_specs)
        .expect("depth-1 split");
    assert_eq!(split_1.split_edge.parent_depth, 1);
    let (g1, g2) = (&split_1.children[0], &split_1.children[1]);

    let too_deep = [split_child_spec(&root_contract, "deep", "src/sub/a.rs", 10)];
    assert!(matches!(
        store.task_split_contracted(g1.task, 25, &too_deep),
        Err(StoreError::Rejected(_))
    ));

    assert_split_provenance(
        &store,
        &[g1.digest],
        &[split_0.split_edge.clone(), split_1.split_edge.clone()],
        &[root_digest, c1.digest, c2.digest, g2.digest],
    );
    assert_split_provenance(
        &store,
        &[g1.digest, g2.digest, c2.digest],
        &[split_0.split_edge, split_1.split_edge],
        &[root_digest, c1.digest],
    );
}

#[test]
fn task_split_contracted_rolls_back_atomically_on_external_lease_collision() {
    let (store, schema) = store("coord_split_rollback");
    let m = mission(&store);
    let parent_task = task(&store, m, "parent rollback");
    let parent_contract = contract(
        parent_task,
        m,
        SOURCE,
        1,
        &[lease("rb/a.rs", Exclusive), lease("rb/b.rs", Exclusive)],
    );
    store
        .task_contract(&parent_contract)
        .expect("parent contract");
    let parent_digest = parent_contract.digest().expect("parent digest");

    // Another open task already holds a conflicting lease on `rb/b.rs`!
    let blocker = task(&store, m, "external blocker");
    let mut client = admin(&schema);
    client
        .execute(
            "insert into coord_leases (source, kind, path, mode, task, revision)
             values ($1, 'file', 'rb/b.rs', 'exclusive', $2, 1)",
            &[&SOURCE, &blocker],
        )
        .expect("insert blocker lease");

    // Child 1 (`rb/a.rs`) succeeds inside the transaction, then Child 2 (`rb/b.rs`)
    // triggers a 23P01 collision against `blocker`. Entire txn MUST roll back!
    let err = store
        .task_split_contracted(
            parent_task,
            100,
            &[
                split_child_spec(&parent_contract, "c1", "rb/a.rs", 50),
                split_child_spec(&parent_contract, "c2", "rb/b.rs", 50),
            ],
        )
        .expect_err("external lease collision must roll back split");
    assert!(
        matches!(&err, StoreError::Rejected(msg) if msg.contains("23P01")),
        "expected Rejected(23P01), got {err:?}"
    );

    let parent_state: String = client
        .query_one(
            "select state from mission_tasks where id = $1",
            &[&parent_task],
        )
        .expect("parent state")
        .get(0);
    assert_eq!(parent_state, "assigned", "parent remains open");

    let total_tasks: i64 = client
        .query_one("select count(*) from mission_tasks", &[])
        .expect("task count")
        .get(0);
    assert_eq!(total_tasks, 2, "only parent and blocker exist; 0 children");

    let parent_lease_count: i64 = client
        .query_one(
            "select count(*) from coord_leases where task = $1",
            &[&parent_task],
        )
        .expect("parent leases")
        .get(0);
    assert_eq!(parent_lease_count, 2, "parent leases restored intact");

    assert_eq!(
        store
            .get_split_edge_by_parent(&parent_digest)
            .expect("no split edge"),
        None
    );
}

#[test]
fn canonical_contract_sql_accepts_valid_split_from_and_refuses_null_or_unknown() {
    let (store, schema) = store("coord_split_canonical");
    let m = mission(&store);
    let t = task(&store, m, "split_from canonical");
    let mut c = contract(t, m, SOURCE, 1, &[lease("src/a.rs", Exclusive)]);
    c.split_from = Some(ContractSplitRef {
        parent_contract: Sha256::of(b"parent"),
        parent_depth: 0,
        parent_budget: 100,
        allocated_budget: 50,
    });
    let canonical = text(&c);

    let mut client = admin(&schema);
    let null_split = canonical.replacen(
        &format!(
            "\"split_from\":{{\"parent_contract\":\"{}\",\"parent_depth\":0,\"parent_budget\":100,\"allocated_budget\":50}}",
            Sha256::of(b"parent")
        ),
        "\"split_from\":null",
        1,
    );
    let extra_field = canonical.replacen(
        "\"allocated_budget\":50",
        "\"allocated_budget\":50,\"extra\":1",
        1,
    );
    for (label, bad) in [
        ("split_from null", null_split),
        ("extra field", extra_field),
    ] {
        let err = client
            .query_one("select spawn_task_contract($1)", &[&bad])
            .expect_err(label);
        assert_eq!(refusal(&err).0, "22023", "{label}");
    }

    store
        .task_contract(&c)
        .expect("valid canonical contract with split_from accepted by SQL");
}
