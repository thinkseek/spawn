//! The canonical spawn-context-v1 text at the SQL boundary, on a real
//! PostgreSQL (`SPAWN_TEST_DATABASE_URL`): `spawn_task_contract` and
//! `spawn_decision_record` take a record only as its canonical bytes, and
//! the 5-argument `spawn_task_reported` takes a handoff only as the valid
//! packet its digest names. Anything else is refused with 22023 and spends
//! nothing: no revision, no decision, no move of the task.

use postgres::Client;
use serde_json::{Value, json};
use spawn_core::coord::LeaseMode::{Exclusive, Shared};
use spawn_core::coord::{
    Canonical, DecisionRecord, HandoffPacket, Sha256, Subject, Supersedes, Text,
};
use spawn_postgres::PostgresStore;

mod common;
use common::coord::{PACKET, contract, lease, refusal, text};
use common::{admin, store};

const SOURCE: &str = "/tmp/spawn-coord-repo";
const MAGIC: &str = "spawn-context-v1\n";

fn mission(store: &PostgresStore) -> i64 {
    store
        .mission_add("canonical", &json!(["/tmp/spawn-coord-repo"]), "human")
        .expect("a mission")
}

fn task(store: &PostgresStore, mission: i64, brief: &str) -> i64 {
    store
        .task_assign(mission, "ephemeral", "w", brief, "default")
        .expect("a task")
}

fn count(client: &mut Client, query: &str) -> i64 {
    client.query_one(query, &[]).expect(query).get(0)
}

/// The coordination records on the control stream.
const RECORDS: &str = "select count(*) from spawn_events where session_id = 'session_control'
    and kind -> 'detail' -> 'record' ->> 'type' in ('task.contracted', 'decision.recorded')";

/// Asserts `function` refuses every offered text with 22023.
fn assert_refused_all(client: &mut Client, function: &str, cases: &[(&str, String)]) {
    for (label, offered) in cases {
        let error = client
            .query_one(&format!("select {function}($1)"), &[offered])
            .expect_err(label);
        let (code, message) = refusal(&error);
        assert_eq!(code, "22023", "{label}: {message}");
    }
}

#[test]
fn a_contract_is_taken_only_as_its_canonical_text() {
    let (store, schema) = store("coord_canonical_contract");
    let m = mission(&store);
    let t = task(&store, m, "t");
    let leases = [lease("src/a.rs", Exclusive), lease("docs/", Shared)];
    let record = contract(t, m, SOURCE, 1, &leases);
    let canonical = text(&record);
    let file = r#"{"path":{"file":"src/a.rs"},"mode":"exclusive"}"#;
    let dir = r#"{"path":{"dir":"docs"},"mode":"shared"}"#;
    let sorted = format!("[{file},{dir}]");
    let head = format!("{{\"task\":{t},\"revision\":1,");
    assert!(
        canonical.contains(&sorted) && canonical.contains(&head),
        "{canonical}"
    );
    let json = serde_json::to_value(&record).expect("json");
    let pretty = serde_json::to_string_pretty(&json).expect("pretty");
    let cases = [
        ("pretty-printed", format!("{MAGIC}{pretty}")),
        (
            "reordered",
            canonical.replacen(&head, &format!("{{\"revision\":1,\"task\":{t},"), 1),
        ),
        (
            "an unknown field",
            canonical.replacen(&head, &format!("{head}\"scope\":\"all\","), 1),
        ),
        (
            "an unsorted set",
            canonical.replacen(&sorted, &format!("[{dir},{file}]"), 1),
        ),
        (
            "a repeated item",
            canonical.replacen(&sorted, &format!("[{file},{file},{dir}]"), 1),
        ),
        (
            "an escape serde never writes",
            canonical.replacen(
                "\"source\":\"/tmp/spawn-coord-repo\"",
                "\"source\":\"/tmp/sp\\u0061wn-coord-repo\"",
                1,
            ),
        ),
        (
            "a float",
            canonical.replacen(&head, &format!("{{\"task\":{t},\"revision\":1.0,"), 1),
        ),
        (
            "a number out of PostgreSQL's range",
            canonical.replacen(&head, &format!("{{\"task\":{t},\"revision\":1e999999,"), 1),
        ),
        ("a trailing newline", format!("{canonical}\n")),
        ("over 64 KiB", format!("{canonical}{}", " ".repeat(65_536))),
        ("JSON that does not parse", format!("{MAGIC}{{\"task\":")),
        ("no magic line", canonical[MAGIC.len()..].to_string()),
    ];
    for (label, offered) in &cases {
        assert_ne!(offered, &canonical, "{label}");
    }
    let mut client = admin(&schema);
    assert_refused_all(&mut client, "spawn_task_contract", &cases);
    assert_eq!(
        count(&mut client, "select count(*) from coord_contracts"),
        0
    );
    assert_eq!(count(&mut client, "select count(*) from coord_leases"), 0);
    assert_eq!(count(&mut client, RECORDS), 0, "nothing appended");
    store
        .task_contract(&record)
        .expect("the canonical text takes revision 1");
    let digest: String = client
        .query_one(
            "select digest from coord_contracts where task = $1 and revision = 1",
            &[&t],
        )
        .expect("revision 1")
        .get(0);
    assert_eq!(digest, record.digest().expect("a digest").to_string());
}

#[test]
fn a_decision_is_taken_only_as_its_canonical_text() {
    let (store, schema) = store("coord_canonical_decision");
    let m = mission(&store);
    let record = DecisionRecord {
        about: Subject::Mission { id: m },
        text: Text::new("Keep the quote.").expect("a text"),
        supersedes: Supersedes::Nothing {},
    };
    let canonical = text(&record);
    let about = format!("{{\"type\":\"mission\",\"id\":{m}}}");
    let decision = |about: &str, said: &str| {
        format!(
            "{MAGIC}{{\"about\":{about},\"text\":{said},\"supersedes\":{{\"type\":\"nothing\"}}}}"
        )
    };
    assert_eq!(decision(&about, "\"Keep the quote.\""), canonical);
    let pretty = serde_json::to_string_pretty(&serde_json::to_value(&record).expect("json"))
        .expect("pretty");
    let cases = [
        ("pretty-printed", format!("{MAGIC}{pretty}")),
        (
            "reordered",
            format!(
                "{MAGIC}{{\"text\":\"Keep the quote.\",\"about\":{about},\"supersedes\":{{\"type\":\"nothing\"}}}}"
            ),
        ),
        (
            "an unknown field",
            canonical.replacen("{\"about\"", "{\"why\":\"x\",\"about\"", 1),
        ),
        (
            "an unknown subject field",
            decision(
                &format!("{{\"type\":\"mission\",\"id\":{m},\"name\":\"x\"}}"),
                "\"x\"",
            ),
        ),
        (
            "the fleet with an id",
            decision(&format!("{{\"type\":\"fleet\",\"id\":{m}}}"), "\"x\""),
        ),
        ("no subject", decision("{\"type\":\"crew\"}", "\"x\"")),
        ("empty", decision(&about, "\"\"")),
        (
            "over 2 KiB",
            decision(&about, &format!("\"{}\"", "x".repeat(2049))),
        ),
        ("a control character", decision(&about, "\"a\\u0007b\"")),
        ("a carriage return", decision(&about, "\"a\\rb\"")),
        (
            "a number out of PostgreSQL's range",
            decision("{\"type\":\"mission\",\"id\":1e999999}", "\"x\""),
        ),
    ];
    let mut client = admin(&schema);
    assert_refused_all(&mut client, "spawn_decision_record", &cases);
    assert_eq!(count(&mut client, RECORDS), 0, "nothing appended");
    assert_eq!(
        count(&mut client, "select count(*) from coord_decisions"),
        0
    );
    let full = DecisionRecord {
        text: Text::new("x".repeat(2048)).expect("2 KiB"),
        ..record
    };
    store.decision_record(&full).expect("2 KiB is in bounds");
    store.decision_record(&record).expect("the canonical text");
    assert_eq!(
        count(&mut client, "select count(*) from coord_decisions"),
        2
    );
}

/// The golden packet, sealed for `task`.
fn packet(task: i64) -> HandoffPacket {
    let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
    packet.task = task;
    packet
}

#[test]
fn a_handoff_is_taken_only_as_the_sealed_packet_its_digest_names() {
    let (store, schema) = store("coord_canonical_handoff");
    let m = mission(&store);
    let t = task(&store, m, "sealed");
    store.task_delivered(t, 1).expect("deliver");
    let handoff = packet(t);
    let value = serde_json::to_value(&handoff).expect("json");
    let digest = handoff.digest().expect("a digest").to_string();
    let edited = |field: &str, to: Value| {
        let mut value = value.clone();
        value[field] = to;
        value
    };
    let mut unknown = value.clone();
    unknown["scope"] = json!("all");
    let mut touched: Vec<Value> = value["touched"].as_array().expect("touched").clone();
    touched.reverse();
    let mut fact = value.clone();
    fact["facts"][0]["evidence"]["type"] = json!("hunch");
    let other = Sha256::of(b"another packet").to_string();
    let cases: [(&str, Value, &str); 8] = [
        ("another packet's digest", value.clone(), &other),
        ("an unknown field", unknown, &digest),
        (
            "an unsorted set",
            edited("touched", json!(touched)),
            &digest,
        ),
        (
            "a task as a string",
            edited("task", json!(t.to_string())),
            &digest,
        ),
        ("an unknown evidence", fact, &digest),
        (
            "an empty blocked outcome",
            edited("outcome", json!({"type": "blocked", "on": []})),
            &digest,
        ),
        (
            "a path out of the tree",
            edited("touched", json!(["../etc/hosts"])),
            &digest,
        ),
        (
            "a .git path",
            edited("touched", json!(["a/.GIT. /config"])),
            &digest,
        ),
    ];
    let mut client = admin(&schema);
    let call = "select spawn_task_reported($1, $2, $3, $4, $5)";
    for (label, offered, digest) in &cases {
        let error = client
            .query_one(
                call,
                &[
                    &t,
                    &handoff.summary.as_str(),
                    &handoff.commit.as_str(),
                    offered,
                    digest,
                ],
            )
            .expect_err(label);
        let (code, message) = refusal(&error);
        assert_eq!(code, "22023", "{label}: {message}");
    }
    let state = |client: &mut Client| -> String {
        client
            .query_one("select state from mission_tasks where id = $1", &[&t])
            .expect("the task")
            .get(0)
    };
    assert_eq!(state(&mut client), "delivered", "no refusal moved the task");
    assert_eq!(
        count(
            &mut client,
            "select count(*) from spawn_events where session_id = 'session_control'
                and kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'"
        ),
        0
    );
    assert!(
        store
            .task_reported_handoff(&handoff)
            .expect("the sealed packet")
    );
    assert_eq!(state(&mut client), "reported");
}
