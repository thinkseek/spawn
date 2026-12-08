//! Decisions, sealed reports and the coordination folds on a real
//! PostgreSQL (`SPAWN_TEST_DATABASE_URL`): decisions in force form a chain;
//! a report sealed with its handoff reads back as its packet beside a prose
//! one; `spawn_control_refold()` rebuilds the `coord_*` tables exactly; and
//! a replay checkpoint of any prefix of the real stream, resumed with the
//! tail `control_record_stream_after` reads, is the whole replay, and never
//! resumes another database's stream.

use postgres::Client;
use serde_json::json;
use spawn_core::control::{
    ControlRecord, ReplayCheckpointError, ReplayState, ReportBody, replay_task_episodes,
};
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{
    Canonical, DecisionRecord, HandoffPacket, Sha256, Subject, Supersedes, Text,
};
use spawn_postgres::PostgresStore;

mod common;
use common::coord::{PACKET, contract, lease, refusal, text};
use common::{admin, store};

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
        Supersedes::Nothing,
    );
    store.decision_record(&first).expect("first decision");
    let second = Supersedes::Decision {
        digest: first.digest().expect("a digest"),
    };
    store
        .decision_record(&decision(Subject::Mission { id: m }, "Drop it.", second))
        .expect("second decision");
    store
        .decision_record(&decision(Subject::Fleet, "One host.", Supersedes::Nothing))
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
        Supersedes::Nothing,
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
        refused(&mut client, &decision(Subject::Fleet, "x", dangling)),
        "22023"
    );
    let nowhere = decision(Subject::Task { id: 999_999 }, "y", Supersedes::Nothing);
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
