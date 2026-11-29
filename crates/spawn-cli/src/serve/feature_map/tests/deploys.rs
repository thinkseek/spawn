#![cfg(test)]

use serde_json::{Value, json};

use super::{
    build, derive, facts_anchored, facts_of, mission, read_map, shipped_by_deploy, spec,
    with_deployed,
};

/// Only a source ending `/missions/spawn.git` is shipped by Spawn's own
/// deploy: a broader suffix would make a mission Spawn does not ship
/// eligible for live.
#[test]
fn only_the_scorecards_exact_source_is_shipped() {
    let shipped = |source: &str| shipped_by_deploy(&json!({"sources": [source]}));
    assert!(shipped("/m/missions/spawn.git"));
    for other in [
        "/m/missions/supply-pa.git",
        "/m/missions/not-spawn.git",
        "/m/missions/myspawn.git",
        "spawn.git",
        "/m/missions/spawn.git/",
        "/m/missions/spawn.git.bak",
    ] {
        assert!(!shipped(other), "{other}");
    }
    assert!(!shipped_by_deploy(&json!({"sources": []})));
    assert!(shipped_by_deploy(
        &json!({"sources": ["/m/missions/flake-doctor.git", "/m/missions/spawn.git"]})
    ));
}

/// The store's deployed-missions fact decides when a row carries it
/// (any project's deploy source, not one path): Spawn RSI shipped,
/// Supply PA and Flake Doctor not, a sourceless mission never; a row
/// without it falls back to the source predicate with the same truth.
#[test]
fn the_stores_deployed_missions_decide_shipped() {
    let mut missions = vec![
        json!({"id": 4, "sources": ["/m/missions/spawn.git"]}),
        json!({"id": 5, "sources": ["/m/missions/supply-pa.git"]}),
        json!({"id": 6, "sources": ["/m/missions/flake-doctor.git"]}),
        json!({"id": 7, "sources": []}),
        json!({"id": 8, "sources": ["/srv/other/acme.git"]}),
    ];
    let fallback: Vec<bool> = missions.iter().map(shipped_by_deploy).collect();
    assert_eq!(fallback, [true, false, false, false, false]);
    // The store says Supply PA and Flake Doctor are undeployed; Acme's
    // source is deployed by a deploy of its own.
    with_deployed(&mut missions, &json!([5, 6]));
    let shipped: Vec<bool> = missions.iter().map(shipped_by_deploy).collect();
    assert_eq!(shipped, [true, false, false, false, true]);
    // An undeployed answer overrides a source the fallback would ship.
    with_deployed(&mut missions, &json!([4, 5, 6, 8]));
    assert!(!shipped_by_deploy(&missions[0]));
    assert!(!shipped_by_deploy(&missions[4]));
}

/// The landing's time is not a deploy's: a deploy at exactly the
/// landing's millisecond did not follow it (strict `>`), so the landing
/// is not live and the gap names it (delivery waits at `>=`).
#[test]
fn a_deploy_at_the_landing_time_does_not_ship_it() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 100, "event": 102})];
    let deployments = vec![json!({"event": 400, "at_ms": 100, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let facts = facts_of(&landings, &[], &deployments, &[]);
    let feature = derive(&spec("same", &[2]), &mission(), &facts);
    assert_eq!(feature["state"], "implemented", "{feature}");
    assert_eq!(feature["live"], false);
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "not_deployed" && gap["objectives"] == json!([2])),
        "{feature}"
    );
}

/// The live anchor comes from the whole deploy log, not the display
/// window: a burst of failures after the last success cannot pull a
/// shipped capability back to implemented.
#[test]
fn a_capability_stays_live_when_the_newest_deploys_fail() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 100, "event": 102})];
    let verifications = vec![json!({"mission": 4, "objective": 2, "result": "pass",
                                    "by": "lead", "how": "looked", "at_ms": 150, "event": 152})];
    // The display window the store returns: the newest outcome first.
    let deployments = vec![
        json!({"event": 900, "at_ms": 900, "ok": false, "head": "f".repeat(40),
               "by": "owner", "reason": "the build failed"}),
        json!({"event": 800, "at_ms": 800, "ok": false, "head": "e".repeat(40),
               "by": "owner", "reason": "the build failed"}),
    ];
    let anchor = json!({"event": 400, "at_ms": 400, "ok": true, "head": "d".repeat(40),
                        "by": "landing", "reason": ""});
    let facts = facts_anchored(&landings, &verifications, &deployments, &anchor, &[]);
    let feature = derive(&spec("shipped", &[2]), &mission(), &facts);
    assert_eq!(feature["state"], "live", "{feature}");
    assert_eq!(feature["evidence"]["deploy"]["event"], 400);
    assert_eq!(
        feature["evidence"]["last_deploy"]["event"], 900,
        "the failure, not the anchor"
    );
    // The anchor the card stands on is the whole-log success.
    let answer = build(
        &[mission()],
        &json!({"landings": landings, "verifications": verifications}),
        &json!(deployments),
        &anchor,
        &json!([]),
        0,
    );
    assert_eq!(answer["live_anchor"]["event"], 400);
    assert_eq!(answer["deploy"]["event"], 900);
}

/// The anchor the route asks the store for is the whole-log success, not
/// the newest of the display window: one successful deploy and then
/// sixty failures still leaves the capability live. Regressing
/// `read_map` to a window-derived anchor fails here.
#[test]
fn the_map_reads_the_live_anchor_from_the_whole_deploy_log() {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL")
        .expect("SPAWN_TEST_DATABASE_URL must point at a disposable database; tests do not skip");
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_live_anchor");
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
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-anchor-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a backlog");
    std::fs::write(
        dir.join("002.json"),
        json!({"id": 2, "title": "Two", "prompt": "Objective 2."}).to_string(),
    )
    .expect("an objective");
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
    record(
        &mut client,
        json!({"type": "task.assigned", "id": 20, "mission_id": 4,
               "kind": "ephemeral", "created_by": "spawn-integrate",
               "agent_id": "agent_20", "session_id": "session_20",
               "objective": 2, "brief": "Objective 2."}),
    );
    record(
        &mut client,
        json!({"type": "task.landed", "id": 20, "from": "a".repeat(40),
               "to": "b".repeat(40)}),
    );
    store
        .verification_record(&json!({"type": "objective.verified", "mission": 4,
                                     "objective": 2, "by": "lead", "how": "read it",
                                     "result": "pass"}))
        .expect("verified");
    // The landing and the success must not share a millisecond: live is
    // strictly after the newest landing.
    std::thread::sleep(std::time::Duration::from_millis(2));
    let anchor = store
        .deploy_record(&json!({"type": "deploy.finished", "ok": true,
                               "head": "c".repeat(40), "by": "landing", "reason": ""}))
        .expect("the success");
    for attempt in 0..60 {
        store
            .deploy_record(&json!({"type": "deploy.finished", "ok": false,
                                   "head": format!("{attempt:040x}"), "by": "owner",
                                   "reason": "the build failed"}))
            .expect("a failure");
    }
    let map = read_map(&store, Some(4), 50).expect("the map");
    assert_eq!(
        map["deploy"]["ok"], false,
        "the display window holds only the failures: {map}"
    );
    assert_eq!(
        map["live_anchor"]["event"], anchor,
        "the whole log's success"
    );
    let feature = map["missions"][0]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|feature| feature["id"] == "objective-002")
        .cloned()
        .unwrap_or_else(|| panic!("objective-002 in {map}"));
    assert_eq!(feature["state"], "live", "{feature}");
    assert_eq!(feature["evidence"]["deploy"]["event"], anchor);
    assert_eq!(feature["evidence"]["last_deploy"]["ok"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deploy recorded before the landing shipped nothing of it; a failed
/// deploy is not an anchor.
#[test]
fn a_deploy_only_makes_live_what_it_followed() {
    let landings =
        vec![json!({"mission": 4, "objective": 2, "task": 20, "landed_ms": 500, "event": 502})];
    let verifications = Vec::new();
    let deployments = vec![
        json!({"event": 900, "at_ms": 900, "ok": false, "head": "f".repeat(40), "by": "owner",
               "reason": "failed"}),
        json!({"event": 400, "at_ms": 400, "ok": true, "head": "d".repeat(40), "by": "landing",
               "reason": ""}),
    ];
    let facts = facts_of(&landings, &verifications, &deployments, &[]);
    let row = derive(&spec("late", &[2]), &mission(), &facts);
    assert_eq!(row["state"], "implemented");
    assert!(
        row["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "not_deployed"),
        "{row}"
    );
    let failed_only = vec![
        json!({"event": 900, "at_ms": 900, "ok": false, "head": "f".repeat(40), "by": "owner",
               "reason": "failed"}),
    ];
    let facts = facts_of(&landings, &verifications, &failed_only, &[]);
    let row = derive(&spec("late", &[2]), &mission(), &facts);
    assert_eq!(row["state"], "implemented", "a failed deploy is no anchor");
}

/// A source Spawn's deploy does not ship is never called live: the map
/// names the gap instead of guessing from the landing.
#[test]
fn a_mission_no_deploy_ships_is_not_live() {
    let landings =
        vec![json!({"mission": 6, "objective": 1, "task": 1, "landed_ms": 100, "event": 2})];
    let verifications = vec![json!({"mission": 6, "objective": 1, "result": "pass",
                                    "by": "lead", "how": "seen", "at_ms": 200, "event": 3})];
    let deployments = vec![json!({"event": 4, "at_ms": 400, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let facts = facts_of(&landings, &verifications, &deployments, &[]);
    let mut row = mission();
    row["id"] = json!(6);
    row["sources"] = json!(["/m/missions/supply-pa.git"]);
    row["tasks"] = json!([]);
    row["objectives"] = json!([
        {"id": 1, "title": "One", "status": "solved",
         "landings": [{"task": 1, "at_ms": 100}], "solved_on_base": null}
    ]);
    assert!(!shipped_by_deploy(&row));
    let feature = derive(&spec("supply", &[1]), &row, &facts);
    assert_eq!(feature["state"], "verified");
    assert_eq!(feature["live"], false);
    assert!(
        feature["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "live_not_observable"),
        "{feature}"
    );
    // The Spawn deploy is not this capability's proof: it ships another
    // source. It stays the newest deploy record, never `deploy`.
    assert_eq!(feature["evidence"]["deploy"], Value::Null, "{feature}");
    assert_eq!(feature["evidence"]["last_deploy"]["event"], 4);
}

/// The whole answer carries the seconds and the deploy it stands on.
#[test]
fn the_answer_says_which_deploy_it_stands_on() {
    let deployments = vec![json!({"event": 9, "at_ms": 90, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let anchor = deployments[0].clone();
    let answer = build(
        &[mission()],
        &json!({"landings": [], "verifications": []}),
        &json!(deployments),
        &anchor,
        &json!([]),
        1000,
    );
    assert_eq!(answer["generated_at_ms"], 1000);
    assert_eq!(answer["live_anchor"]["event"], 9);
    assert_eq!(answer["missions"][0]["counts"]["features"], 5);
    // The accepted, ungated task test below is a different mission.
    let mut ungated = mission();
    ungated["gate"] = Value::Null;
    let answer = build(
        &[ungated],
        &json!({"landings": [], "verifications": []}),
        &json!([]),
        &Value::Null,
        &json!([]),
        1000,
    );
    assert!(
        answer["missions"][0]["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|feature| feature["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gap| gap["kind"] == "accepted_without_landing"))
    );
}
