//! The feature map's own reads (crates/spawn-postgres/src/features.rs): the
//! newest deploy records (the only evidence a capability is live) and every
//! open mission's blocker (a halt, the owner's pause, a red main). Also the
//! mission setting that names the mapping file, which is validated but
//! never stores a status.
//!
//! A real database is required (`SPAWN_TEST_DATABASE_URL`); every case runs
//! in a schema of its own.

use postgres::Client;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

mod common;
use common::{admin, store};

fn mission(client: &mut Client, id: i64, sources: &Value) {
    client
        .query_one(
            "select spawn_control_record($1)",
            &[
                &json!({"type": "mission.added", "id": id, "text": format!("mission {id}"),
                      "origin": "human", "sources": sources}),
            ],
        )
        .expect("a mission");
}

fn deploy(store: &PostgresStore, head: &str, ok: bool) -> i64 {
    store
        .deploy_record(&json!({"type": "deploy.finished", "ok": ok, "head": head,
                               "by": "landing", "reason": if ok { "" } else { "the build" }}))
        .expect("a deploy")
}

/// The deploys are read newest first, bounded, with the fields a live claim
/// stands on; a failed deploy is there too, so the page can show it.
#[test]
fn deploy_facts_are_newest_first_and_bounded() {
    let (store, _schema) = store("feature_deploys");
    assert_eq!(store.deploy_facts(50).expect("no deploys yet"), json!([]));
    let first = deploy(&store, &"a".repeat(40), true);
    let second = deploy(&store, &"b".repeat(40), false);
    let all = store.deploy_facts(50).expect("the deploys");
    let rows = all.as_array().expect("an array");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["event"], second, "newest first");
    assert_eq!(rows[0]["ok"], false);
    assert_eq!(rows[0]["reason"], "the build");
    assert_eq!(rows[1]["event"], first);
    assert_eq!(rows[1]["ok"], true);
    assert_eq!(rows[1]["head"], "a".repeat(40));
    assert_eq!(rows[1]["by"], "landing");
    assert!(rows[1]["at_ms"].as_i64().is_some(), "{all}");
    assert_eq!(
        store
            .deploy_facts(1)
            .expect("one")
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// The live anchor is the newest success over the whole log, not the newest
/// 50: a burst of failures after the last good deploy must not hide it.
#[test]
fn the_live_anchor_is_found_outside_the_newest_fifty_deploys() {
    let (store, _schema) = store("feature_live_anchor");
    assert_eq!(
        store.live_deploy_fact().expect("no deploy yet"),
        Value::Null
    );
    let success = deploy(&store, &"a".repeat(40), true);
    // 60 newer failures: the success falls out of deploy_facts(50).
    for _ in 0..60 {
        deploy(&store, &"b".repeat(40), false);
    }
    let window = store.deploy_facts(50).expect("the display window");
    let rows = window.as_array().expect("an array");
    assert_eq!(rows.len(), 50);
    assert!(
        rows.iter().all(|row| row["ok"] == false),
        "the window holds only failures: {window}"
    );
    let anchor = store.live_deploy_fact().expect("the live anchor");
    assert_eq!(anchor["event"], success);
    assert_eq!(anchor["ok"], true);
    assert_eq!(anchor["head"], "a".repeat(40));
    assert!(anchor["at_ms"].as_i64().is_some(), "{anchor}");
}

/// A halted mission, a paused one and a red main are named with the record
/// that says so; a healthy mission is not in the list.
#[test]
fn mission_blockers_name_halt_pause_and_red_main() {
    let (store, schema) = store("feature_blockers");
    let mut client = admin(&schema);
    mission(&mut client, 1, &json!(["/m/missions/spawn.git"]));
    mission(&mut client, 2, &json!(["/m/missions/other.git"]));
    mission(&mut client, 3, &json!(["/m/missions/red.git"]));
    // Halt 1, pause 2, leave 3 healthy but red.
    client
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "mission.halted", "id": 1, "reason": "the gate rejected three"})],
        )
        .expect("a halt");
    let pause = store.mission_pause(2, Some("owner hold")).expect("a pause");
    client
        .execute(
            "insert into mission_source_reds
                    (source, event, main, scenario, failures, since_ms, red_ms, tasks)
             values ('/m/missions/red.git', 9, $1, '137.sh', $2, 10, 20, '[]')",
            &[
                &"c".repeat(40),
                &json!(["spawn-core::fold::refold_matches"]),
            ],
        )
        .expect("a red main");
    let blockers = store.mission_blockers().expect("the blockers");
    let row = |id: i64| {
        blockers
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .cloned()
            .expect("a row")
    };
    assert_eq!(row(1)["halt"]["reason"], "the gate rejected three");
    assert!(row(1)["halt"]["event"].as_i64().is_some());
    assert_eq!(row(2)["paused"]["event"], pause);
    assert_eq!(row(2)["paused"]["reason"], "owner hold");
    assert!(row(2)["paused"]["at_ms"].as_i64().is_some());
    assert_eq!(row(3)["main_red"]["scenario"], "137.sh");
    assert_eq!(row(3)["main_red"]["main"], "c".repeat(40));
    assert_eq!(row(3)["main_red"]["since_ms"], 10);
    assert_eq!(row(3)["main_red"]["probed_ms"], Value::Null);
    assert_eq!(
        row(3)["main_red"]["failures"],
        json!(["spawn-core::fold::refold_matches"])
    );
    assert_eq!(row(3)["halt"], Value::Null);
    assert_eq!(row(3)["paused"], Value::Null);
}

/// `objectives.features` is an absolute path the owner sets and clears like
/// any other setting; a relative one is refused. Nothing about a
/// capability's state is stored beside it.
#[test]
fn the_feature_map_path_is_a_mission_setting_an_absolute_file_path() {
    let (store, _schema) = store("feature_setting");
    let mission = store
        .mission_add("Spawn RSI", &json!([]), "human")
        .expect("a mission");
    let good = json!({"backlog": "/m/backlog", "resident": "rsi",
                      "features": "/m/rsi/features.json"});
    store
        .mission_configure(mission, Some("/m/gate"), "gate", None, Some(&good), &[])
        .expect("an absolute features path");
    let read = store.objective_missions().expect("the mission");
    assert_eq!(read[0]["objectives"]["features"], "/m/rsi/features.json");
    assert_eq!(read[0]["objectives"]["backlog"], "/m/backlog");

    let relative = json!({"backlog": "/m/backlog", "resident": "rsi",
                          "features": "features.json"});
    let refused = store
        .mission_configure(mission, Some("/m/gate"), "gate", None, Some(&relative), &[])
        .expect_err("a relative path");
    assert!(refused.to_string().contains("absolute path"), "{refused}");

    let cleared = store
        .mission_reconfigure(mission, &json!({"objectives": {"features": null}}))
        .expect("a cleared path");
    assert!(
        cleared["after"]["objectives"].get("features").is_none(),
        "{cleared}"
    );
    let read = store.objective_missions().expect("the mission");
    assert!(read[0]["objectives"].get("features").is_none());
}

/// The feature map reads every open mission with objectives or a source (a
/// review mission, a new project), in the objective missions' row shape;
/// the objective missions stay those with objectives alone.
#[test]
fn feature_missions_add_review_missions_with_sources_to_objective_missions() {
    let (store, _schema) = store("feature_missions");
    let objective = store.mission_add("RSI", &json!([]), "human").unwrap();
    store
        .mission_configure(
            objective,
            Some("/m/gate"),
            "gate",
            None,
            Some(&json!({"backlog": "/m/backlog", "resident": "rsi"})),
            &[],
        )
        .unwrap();
    let review = store
        .mission_add("Project", &json!(["/m/project.git"]), "human")
        .unwrap();
    store.mission_add("Talk", &json!([]), "human").unwrap();
    let ids = |rows: Value| -> Vec<i64> {
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["id"].as_i64().unwrap()).collect()
    };
    assert_eq!(ids(store.objective_missions().unwrap()), [objective]);
    let features = store.feature_missions().unwrap();
    assert_eq!(ids(features.clone()), [objective, review]);
    assert_eq!(features[1]["objectives"], Value::Null);
    assert_eq!(features[1]["gate"], Value::Null);
    assert_eq!(features[1]["sources"], json!(["/m/project.git"]));
    assert_eq!(features[1]["tasks"], json!([]));
    let objective_row = &store.objective_missions().unwrap()[0];
    assert_eq!(&features[0], objective_row, "the same row shape");
}

/// A mission's live snapshot is stored by head, keeps its sync record and
/// attempts until a clean registry resets them, and reads back by id.
#[test]
fn the_live_feature_map_keeps_its_sync_record_until_clean() {
    let (store, _schema) = store("feature_map_rows");
    assert_eq!(store.feature_map_rows().unwrap(), json!({}));
    let path = "docs/feature-map/registry.json";
    let counts = json!({"in_scope": 2, "unassociated_wild": 2, "stale_references": 0});
    store
        .feature_map_upsert(9, &"a".repeat(40), path, None, &counts, false, None)
        .unwrap();
    store
        .feature_map_sync_mark(9, Some(&"a".repeat(40)), Some(77), 2)
        .unwrap();
    store
        .feature_map_upsert(9, &"b".repeat(40), path, Some("{}"), &counts, false, None)
        .unwrap();
    let row = &store.feature_map_rows().unwrap()["9"];
    assert_eq!(row["head_commit"], "b".repeat(40));
    assert_eq!(row["registry_path"], path);
    assert_eq!(row["registry"], "{}");
    assert_eq!(row["counts"], counts);
    assert_eq!(row["sync_commit"], "a".repeat(40));
    assert_eq!(row["sync_task"], 77);
    assert_eq!(row["sync_attempts"], 2, "unclean keeps the attempts");
    assert!(row["updated_at_ms"].as_i64().is_some(), "{row}");
    assert!(row.get("mission_id").is_none());
    assert_eq!(
        row["backlog"],
        Value::Null,
        "no relative backlog, none stored"
    );
    store
        .feature_map_upsert(9, &"c".repeat(40), path, Some("{}"), &json!({}), true, None)
        .unwrap();
    let row = &store.feature_map_rows().unwrap()["9"];
    assert_eq!(row["sync_attempts"], 0, "clean resets them");
    assert_eq!(row["sync_task"], 77, "the task is the sync's to clear");
    store.feature_map_sync_mark(9, None, None, 0).unwrap();
    let row = &store.feature_map_rows().unwrap()["9"];
    assert_eq!(row["sync_task"], Value::Null);
    assert_eq!(row["sync_commit"], Value::Null);
}

/// A relative backlog's files at head are stored as JSONB, read back whole
/// by id, replaced by the next snapshot and cleared by one without them.
#[test]
fn the_live_feature_map_round_trips_a_relative_backlog() {
    let (store, _schema) = store("feature_map_backlog");
    let path = "docs/feature-map/registry.json";
    let backlog = json!({"path": "rsi/backlog", "files": [
        {"path": "rsi/backlog/1.json", "text": "{\"id\": 1, \"prompt\": \"p\"}"},
        {"path": "rsi/backlog/2.json", "text": "{\"id\": 2, \"prompt\": \"é\\n\"}"}]});
    let head = "a".repeat(40);
    store
        .feature_map_upsert(9, &head, path, None, &json!({}), false, Some(&backlog))
        .unwrap();
    assert_eq!(store.feature_map_rows().unwrap()["9"]["backlog"], backlog);
    let next = json!({"path": "rsi/backlog", "files": []});
    store
        .feature_map_upsert(9, &head, path, None, &json!({}), false, Some(&next))
        .unwrap();
    assert_eq!(store.feature_map_rows().unwrap()["9"]["backlog"], next);
    store
        .feature_map_upsert(9, &"b".repeat(40), path, None, &json!({}), false, None)
        .unwrap();
    assert_eq!(
        store.feature_map_rows().unwrap()["9"]["backlog"],
        Value::Null
    );
}

/// A mission's signed baseline is keyed by (mission, commit), replaced whole
/// on a re-sign, and absent for any other mission or commit.
#[test]
fn feature_attestations_upsert_and_read_back_by_mission_and_commit() {
    let (store, _schema) = store("feature_attestations");
    let commit = "a".repeat(40);
    assert_eq!(store.feature_attestation_get(9, &commit).unwrap(), None);
    assert_eq!(
        store
            .feature_attestation_upsert(9, &commit, "stmt-1", "sig-1")
            .unwrap(),
        1
    );
    let row = store.feature_attestation_get(9, &commit).unwrap().unwrap();
    assert_eq!(row["statement"], "stmt-1");
    assert_eq!(row["signature"], "sig-1");
    assert!(row["at_ms"].as_i64().is_some(), "{row}");
    store
        .feature_attestation_upsert(9, &commit, "stmt-2", "sig-2")
        .unwrap();
    let row = store.feature_attestation_get(9, &commit).unwrap().unwrap();
    assert_eq!(
        (row["statement"].as_str(), row["signature"].as_str()),
        (Some("stmt-2"), Some("sig-2"))
    );
    assert_eq!(store.feature_attestation_get(10, &commit).unwrap(), None);
    assert_eq!(
        store.feature_attestation_get(9, &"b".repeat(40)).unwrap(),
        None
    );
}

#[test]
fn feature_runtime_probes_upsert_and_read_back_by_mission() {
    let (store, _schema) = store("feature_runtime_probes");
    let commit = "a".repeat(40);
    assert_eq!(store.feature_runtime_probes_get(&[9]).unwrap(), json!([]));
    let probe = spawn_postgres::FeatureRuntimeProbe {
        mission_id: 9,
        target_kind: "route",
        target: "/api/features",
        commit: &commit,
        status: "healthy",
        source: "http_probe",
        detail: Some("200 OK"),
        observed_at_ms: 10_000,
        expires_at_ms: 70_000,
    };
    assert_eq!(store.feature_runtime_probe_upsert(&probe).unwrap(), 1);
    let rows = store.feature_runtime_probes_get(&[9]).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["target_kind"], "route");
    assert_eq!(rows[0]["target"], "/api/features");
    assert_eq!(rows[0]["status"], "healthy");
    assert_eq!(rows[0]["detail"], "200 OK");

    let updated = spawn_postgres::FeatureRuntimeProbe {
        status: "red",
        detail: Some("500 internal error"),
        observed_at_ms: 20_000,
        expires_at_ms: 80_000,
        ..probe
    };
    store.feature_runtime_probe_upsert(&updated).unwrap();
    let rows = store.feature_runtime_probes_get(&[9]).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["status"], "red");
    assert_eq!(rows[0]["observed_at_ms"], 20_000);
    assert_eq!(store.feature_runtime_probes_get(&[10]).unwrap(), json!([]));
}

/// Every mission whose first source is one of a set, in any state (a closed
/// sibling's landings still moved the shared main), and each such source's
/// recorded `source.moved` edges, oldest first.
#[test]
fn source_missions_span_every_state_and_moves_come_oldest_first() {
    let (store, _schema) = store("feature_source_missions");
    let (shared, other) = ("/m/shared.git", "/m/other.git");
    let open = store
        .mission_add("open", &json!([shared]), "human")
        .expect("open");
    let done = store
        .mission_add("done", &json!([shared, other]), "human")
        .expect("done");
    store
        .mission_add("other", &json!([other, shared]), "human")
        .expect("other");
    store.mission_close(done, "done", "shipped").expect("close");
    // An empty exclude list returns every matching mission in every state,
    // as a lean id/sources/tasks projection.
    let rows = store
        .source_missions(&[shared], &[])
        .expect("source missions");
    let ids: Vec<i64> = rows
        .as_array()
        .expect("rows")
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .collect();
    assert_eq!(ids, [open, done], "{rows}");
    let done_row = store
        .mission_by_id(done)
        .expect("done lookup")
        .expect("done row");
    assert_eq!(done_row["state"], "done");
    // The lean projection carries only id, sources and tasks (no state/gates/
    // retired/resident/solved_on_base).
    for row in rows.as_array().expect("rows") {
        let object = row.as_object().expect("object");
        assert_eq!(
            object.keys().collect::<Vec<_>>(),
            vec!["id", "sources", "tasks"],
            "{row}"
        );
        assert!(row["tasks"].is_array(), "{row}");
        assert!(row.get("state").is_none(), "lean rows omit state: {row}");
        assert!(row.get("gates").is_none(), "lean rows omit gates: {row}");
        assert!(
            row.get("retired").is_none(),
            "lean rows omit retired: {row}"
        );
        assert!(
            row.get("solved_on_base").is_none(),
            "lean rows omit solved_on_base: {row}"
        );
        assert!(
            row.get("resident").is_none(),
            "lean rows omit resident: {row}"
        );
    }
    // Excluding the loaded page ids leaves exactly the extra siblings (the
    // closed `done`), which is what read_map fetches.
    let extra = store
        .source_missions(&[shared], &[open])
        .expect("extra source missions");
    let extra_ids: Vec<i64> = extra
        .as_array()
        .expect("extra rows")
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .collect();
    assert_eq!(extra_ids, [done], "{extra}");
    // Excluding every matching id returns an empty aggregate.
    let none = store
        .source_missions(&[shared], &[open, done])
        .expect("no extra");
    assert_eq!(none, json!([]));

    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    store.source_moved(shared, &a, &b).expect("a to b");
    store.source_moved(other, &a, &c).expect("another source");
    store.source_moved(shared, &b, &c).expect("b to c");
    let moves = store
        .source_moved_transitions(&[shared, "/m/none.git"])
        .expect("moves");
    assert_eq!(moves.keys().collect::<Vec<_>>(), [shared]);
    let edges: Vec<(&str, &str)> = moves[shared]
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    assert_eq!(edges, [(a.as_str(), b.as_str()), (b.as_str(), c.as_str())]);
    assert!(moves[shared][0].session_seq < moves[shared][1].session_seq);
}
