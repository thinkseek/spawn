#![cfg(test)]

use serde_json::{Value, json};

use super::{Source, build, derive, facts_of, mission, spec};

/// A backlog that could not be read is named in the answer: the page
/// must not show empty columns as "no capabilities".
#[test]
fn a_backlog_that_cannot_be_read_is_named_in_the_answer() {
    let mut row = mission();
    row["objectives"] = json!([]);
    row["backlog_error"] = json!("read /backlog: No such file or directory");
    let answer = build(
        &[row],
        &json!({"landings": [], "verifications": []}),
        &json!([]),
        &Value::Null,
        &json!([]),
        0,
    );
    assert_eq!(
        answer["missions"][0]["backlog_error"],
        "read /backlog: No such file or directory"
    );
    assert_eq!(answer["missions"][0]["features"], json!([]));
    let readable = mission();
    let answer = build(
        &[readable],
        &json!({"landings": [], "verifications": []}),
        &json!([]),
        &Value::Null,
        &json!([]),
        0,
    );
    assert_eq!(answer["missions"][0]["backlog_error"], Value::Null);
}

/// A capability's provenance includes the native records that already
/// exist: its objective, a task a person assigned, its verification and
/// the deploy that made it live. External sources stay links; nothing
/// here changes the derived state.
#[test]
fn sources_link_native_objectives_tasks_verifications_and_the_deploy() {
    let landings =
        vec![json!({"mission": 4, "objective": 4, "task": 40, "landed_ms": 100, "event": 102})];
    let verifications = vec![json!({"mission": 4, "objective": 4, "result": "pass",
                                    "by": "lead", "how": "seen", "at_ms": 150, "event": 152})];
    let deployments = vec![json!({"event": 400, "at_ms": 250, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let facts = facts_of(&landings, &verifications, &deployments, &[]);
    let mut row = mission();
    row["id"] = json!(4);
    row["objectives"] = json!([
        {"id": 4, "title": "Four", "status": "solved", "landings": [],
         "solved_on_base": null}
    ]);
    let feature = derive(&spec("four", &[4]), &row, &facts);
    let refs: Vec<&str> = feature["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["ref"].as_str().unwrap())
        .collect();
    assert!(refs.contains(&"objective:4/004"), "{refs:?}");
    assert!(refs.contains(&"task:40"), "{refs:?}");
    assert!(refs.contains(&"verification:4/004"), "{refs:?}");
    assert!(refs.contains(&"deploy:400"), "{refs:?}");
    assert_eq!(feature["state"], "live");
    // An external source is a link, never a native record.
    let mut external = spec("x", &[4]);
    external.sources.push(Source {
        kind: "issue".to_string(),
        reference: "issue:63".to_string(),
        url: Some("https://github.com/thinkseek/spawn/issues/63".to_string()),
        title: None,
        native: None,
    });
    let feature = derive(&external, &row, &facts);
    let issue = feature["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["ref"] == "issue:63")
        .expect("the external source");
    assert_eq!(issue["native"], false);
    assert_eq!(issue["linked"], false);
    assert_eq!(issue["url"], "https://github.com/thinkseek/spawn/issues/63");
}

/// A mission's pause, halt or red main blocks its capabilities; a
/// feature with no task in flight is unowned; one with a task is not.
#[test]
fn blocked_and_unowned_come_from_the_records() {
    let blockers = vec![json!({"id": 4, "halt": null,
                               "paused": {"reason": "owner hold", "event": 7, "at_ms": 70},
                               "main_red": null})];
    let facts = facts_of(&[], &[], &[], &blockers);
    let mut row = mission();
    row["tasks"] = json!([
        {"id": 60, "state": "delivered", "kind": "ephemeral", "agent_id": "a60",
         "session_id": "s60", "objective": 1, "revisions": 0, "candidate": null,
         "base": null, "updated_at_ms": 600, "review_note": null, "gates": []}
    ]);
    let working = derive(&spec("one", &[1]), &row, &facts);
    assert_eq!(working["blocked"]["kind"], "mission_paused");
    assert_eq!(working["blocked"]["reason"], "owner hold");
    assert_eq!(working["unowned"], false);
    assert_eq!(working["owner"]["task"], 60);
    let idle = derive(&spec("five", &[5]), &row, &facts);
    assert_eq!(idle["blocked"]["kind"], "mission_paused");
    assert_eq!(idle["unowned"], true);
}

/// A cancelled task with nothing newer in flight is blocked; a revise
/// is still in flight (the worker gets it again), so it is not.
#[test]
fn a_cancelled_task_is_blocked_but_a_revision_is_not() {
    let facts = facts_of(&[], &[], &[], &[]);
    let mut row = mission();
    row["tasks"] = json!([
        {"id": 70, "state": "cancelled", "kind": "ephemeral", "agent_id": "a70",
         "session_id": "s70", "objective": 1, "revisions": 1, "candidate": null,
         "base": null, "updated_at_ms": 700, "review_note": null,
         "gates": [{"verdict": "rejected", "reason": "137.sh failed", "at_ms": 690}]}
    ]);
    let feature = derive(&spec("one", &[1]), &row, &facts);
    assert_eq!(feature["state"], "planned");
    assert_eq!(feature["blocked"]["kind"], "cancelled");
    assert_eq!(feature["blocked"]["reason"], "137.sh failed");
    assert_eq!(feature["unowned"], true);
    row["tasks"] = json!([
        {"id": 71, "state": "revise", "kind": "ephemeral", "agent_id": "a71",
         "session_id": "s71", "objective": 1, "revisions": 1, "candidate": null,
         "base": null, "updated_at_ms": 710, "review_note": "add the test", "gates": []}
    ]);
    let feature = derive(&spec("one", &[1]), &row, &facts);
    assert_eq!(feature["blocked"], Value::Null);
    assert_eq!(feature["unowned"], false);
}

/// Through a real store: four objectives, one left planned, one landed
/// and unverified, one landed and verified after the deploy, one landed
/// and verified before it. The map reads the four states from the
/// records, not from the tasks' shapes.
#[test]
#[allow(clippy::too_many_lines)] // one mission's four objectives, in order
fn the_store_gives_the_map_the_four_states() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_states");
    let store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
        &url,
        &schema,
        &spawn_postgres::testing::test_connect_options(),
    )
    .expect("a schema of its own, migrated");
    let separator = if url.contains('?') { '&' } else { '?' };
    let owner = format!("{url}{separator}options=-csearch_path%3D{schema}");
    let mut client =
        postgres::Client::connect(&owner, postgres::NoTls).expect("the owner connects");
    let dir = std::env::temp_dir().join(format!("spawn-feature-states-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a backlog");
    for objective in 1..=4 {
        std::fs::write(
            dir.join(format!("{objective:03}.json")),
            json!({"id": objective, "title": format!("Capability {objective}"),
                   "prompt": format!("Objective {objective}.")})
            .to_string(),
        )
        .expect("an objective");
    }
    let record = |client: &mut postgres::Client, value: Value| {
        client
            .query_one("select spawn_control_record($1)", &[&value])
            .expect("a control record");
    };
    record(
        &mut client,
        json!({"type": "mission.added", "id": 4, "text": "Spawn RSI",
               "origin": "human", "sources": ["/m/missions/spawn.git"]}),
    );
    client
        .query_one(
            "select spawn_mission_configure($1, $2, $3, $4, $5)",
            &[
                &4_i64,
                &"/g",
                &"gate",
                &None::<Value>,
                &json!({"backlog": dir.display().to_string(), "resident": "rsi"}),
            ],
        )
        .expect("configured");
    let assign = |client: &mut postgres::Client, task: i64, objective: i64| {
        record(
            client,
            json!({"type": "task.assigned", "id": task, "mission_id": 4,
                   "kind": "ephemeral", "created_by": "spawn-integrate",
                   "agent_id": format!("agent_{task}"),
                   "session_id": format!("session_{task}"),
                   "objective": objective, "brief": format!("Capability {objective}")}),
        );
        record(
            client,
            json!({"type": "task.landed", "id": task, "from": "a".repeat(40),
                   "to": format!("{:040x}", task)}),
        );
    };
    // 3 lands and is verified, then the deploy ships it: live.
    assign(&mut client, 3, 3);
    store
        .verification_record(&json!({"type": "objective.verified", "mission": 4,
                                     "objective": 3, "by": "lead", "how": "read it",
                                     "result": "pass"}))
        .expect("3 verified");
    store
        .deploy_record(&json!({"type": "deploy.finished", "ok": true,
                               "head": "b".repeat(40), "by": "landing", "reason": ""}))
        .expect("a deploy");
    // 2 lands and is verified after it: verified, not live.
    assign(&mut client, 2, 2);
    store
        .verification_record(&json!({"type": "objective.verified", "mission": 4,
                                     "objective": 2, "by": "lead", "how": "read it",
                                     "result": "pass"}))
        .expect("2 verified");
    // 1 lands and is never verified: implemented.
    assign(&mut client, 1, 1);
    // 4 is never assigned: planned.
    let missions = crate::serve::objective_missions(&store).expect("the missions");
    let map = build(
        &missions,
        &store.verification_facts().expect("the verifications"),
        &store.deploy_facts(50).expect("the deploys"),
        &store.live_deploy_fact().expect("the live anchor"),
        &store.mission_blockers().expect("the blockers"),
        0,
    );
    let feature = |id: &str| {
        map["missions"][0]["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|feature| feature["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} in {map}"))
    };
    assert_eq!(feature("objective-004")["state"], "planned");
    assert_eq!(feature("objective-001")["state"], "implemented");
    assert_eq!(feature("objective-001")["verified"], false);
    assert_eq!(feature("objective-002")["state"], "verified");
    assert_eq!(feature("objective-002")["live"], false);
    assert_eq!(feature("objective-003")["state"], "live");
    assert!(
        feature("objective-003")["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["kind"] == "deploy"),
        "{map}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
