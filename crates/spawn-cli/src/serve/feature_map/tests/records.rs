#![cfg(test)]

use serde_json::{Value, json};

use super::super::chain_proof::{SingleTruthContext, VerifiedTaskProof};
use super::{build, build_with_fallback, mission, read_map};

/// A backlog that could not be read is named in the answer: the page
/// must not show empty columns as "no capabilities".
#[test]
fn a_backlog_that_cannot_be_read_is_named_in_the_answer() {
    let mut row = mission();
    row["objectives"] = json!([]);
    row["backlog_error"] = json!("read /backlog: No such file or directory");
    let answer = build(&[row], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(
        answer["missions"][0]["backlog_error"],
        "read /backlog: No such file or directory"
    );
    assert_eq!(answer["missions"][0]["features"], json!([]));
    let readable = mission();
    let answer = build(&[readable], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(answer["missions"][0]["backlog_error"], Value::Null);
}

/// A capability's provenance includes linked native records (objective,
/// task, deploy) while external references remain unlinked links.
#[test]
fn sources_link_native_objectives_tasks_and_the_deploy() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-feature-sources-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    std::fs::write(
        &reg_path,
        json!({
            "schema_version": 1,
            "features": [{
                "id": "four",
                "title": "Four",
                "kind": "capability",
                "provenance": {
                    "objectives": ["4/004"],
                    "tasks": ["40"],
                    "deploys": ["400"],
                    "artifacts": ["docs/spec.md"]
                }
            }]
        })
        .to_string(),
    )
    .expect("write registry");

    let deployments = vec![json!({"event": 400, "at_ms": 250, "ok": true,
                                  "head": "d".repeat(40), "by": "landing", "reason": ""})];
    let mut row = mission();
    row["id"] = json!(4);
    row["features_file"] = json!(reg_path.display().to_string());
    row["objectives"] = json!([
        {"id": 4, "title": "Four", "status": "solved", "landings": [],
         "solved_on_base": null}
    ]);
    row["tasks"] = json!([
        {"id": 40, "state": "landed", "kind": "ephemeral", "agent_id": "a40",
         "session_id": "s40", "objective": 4, "revisions": 0, "candidate": null,
         "base": null, "updated_at_ms": 200, "review_note": null, "brief": "do four",
         "gates": []}
    ]);
    let answer = build(&[row], &json!(deployments), &deployments[0], &json!([]), 0);
    let _ = std::fs::remove_dir_all(&dir);

    let feature = &answer["missions"][0]["features"][0];
    let refs: Vec<&str> = feature["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["ref"].as_str().unwrap())
        .collect();
    assert!(refs.contains(&"objective:4/004"), "{refs:?}");
    assert!(refs.contains(&"task:40"), "{refs:?}");
    assert!(refs.contains(&"deploy:400"), "{refs:?}");
    let artifact = feature["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["ref"] == "artifact:docs/spec.md")
        .expect("external artifact link");
    assert_eq!(artifact["native"], false);
    assert_eq!(artifact["linked"], false);

    // At one moment: the deploy version, the (unsigned) task-line baseline,
    // the verification source and runtime are separate fields, and the
    // answer's clock and build head name the same read.
    let mission_row = &answer["missions"][0];
    let evidence = &mission_row["release_evidence"];
    assert_eq!(evidence["deploy"]["event"], 400);
    assert_eq!(evidence["deploy"]["head"], "d".repeat(40));
    assert_eq!(evidence["baseline"]["commit"], "b");
    assert_eq!(evidence["baseline"]["signed"], false);
    assert_eq!(evidence["verification"]["source"], "single_truth");
    assert_eq!(evidence["runtime"]["state"], "unknown");
    assert_eq!(answer["generated_at_ms"], 0);
    assert_eq!(answer["server_build_head"], "d".repeat(40));
    assert_eq!(
        feature["release_evidence"]["deploy"]["head"],
        "d".repeat(40)
    );
    assert_eq!(feature["release_evidence"]["runtime"]["state"], "unknown");
}

/// A mission's pause or halt surfaces cleanly on `mission["blocker"]`.
#[test]
fn mission_pause_blocker_comes_from_the_records() {
    let blockers = vec![json!({"id": 4, "halt": null,
                               "paused": {"reason": "owner hold", "event": 7, "at_ms": 70},
                               "main_red": null})];
    let row = mission();
    let answer = build(&[row], &json!([]), &Value::Null, &json!(blockers), 0);
    assert_eq!(answer["missions"][0]["blocker"]["kind"], "mission_paused");
    assert_eq!(answer["missions"][0]["blocker"]["reason"], "owner hold");
}

/// Through a real store: objectives, deploys, and uncontracted records stay
/// strictly `undefined` in `single_truth` with no legacy heuristic promotion.
#[test]
#[allow(clippy::too_many_lines)]
fn the_store_gives_the_map_anchors_and_single_truth() {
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
    // Legacy `task.landed` + `verification_record` without signed chain proofs
    // no longer fabricate `state` or `live`; Single Truth remains `undefined`.
    let map = read_map(&store, Some(4), 50).expect("read_map");
    assert_eq!(map["live_anchor"]["head"], "b".repeat(40));
    assert_eq!(map["server_build_head"], "b".repeat(40));
    // Same moment, same answer: the counts, the deploy version and the
    // evidence source all name this read of the records.
    let mission_row = &map["missions"][0];
    let evidence = &mission_row["release_evidence"];
    // This project's source is not Spawn's own: the global anchor is not its
    // deploy version (the anchor stays scoped, as `live_anchor` itself shows).
    assert!(evidence["deploy"].is_null());
    assert_eq!(evidence["verification"]["counts"]["undefined"], 4);
    assert_eq!(evidence["verification"]["source"], "single_truth");
    assert_eq!(evidence["runtime"]["state"], "unknown");
    assert!(map["generated_at_ms"].is_i64());
    let feature = |id: &str| {
        map["missions"][0]["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|feature| feature["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} in {map}"))
    };
    for id in [
        "objective-001",
        "objective-002",
        "objective-003",
        "objective-004",
    ] {
        let row = feature(id);
        assert_eq!(row["single_truth"]["kind"], "undefined", "{row}");
        assert!(row["release_evidence"]["deploy"].is_null());
        assert_eq!(
            row["release_evidence"]["verification"]["state"],
            "undefined"
        );
        assert_eq!(row["release_evidence"]["verification"]["source"], "none");
        assert_eq!(row["release_evidence"]["runtime"]["state"], "unknown");
        assert!(row.get("state").is_none(), "legacy state removed: {row}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Unmapped backlog objectives emit canonical `"id"` (alongside legacy
/// `"objective"`), and `main_red` blockers distinguish an active failure on
/// the current baseline from a stale historical failure superseded by a newer
/// deploy or baseline move.
#[test]
fn unmapped_emits_id_and_main_red_tracks_staleness_and_failures() {
    let red_main = "163aba1800000000000000000000000000000000";
    let newer_main = "efcd63cb00000000000000000000000000000000";
    let mut active_mission = mission();
    active_mission["baseline"] = json!(red_main);
    let blockers = vec![json!({
        "id": 4,
        "halt": null,
        "paused": null,
        "main_red": {
            "scenario": "check-tests.sh",
            "main": red_main,
            "since_ms": 1_000,
            "red_ms": 2_000,
            "probed_ms": null,
            "failures": [
                {"test": "spawn_core::fold::refold_matches", "message": "failed"},
                {"test": "spawn_core::fold::refold_matches", "message": "dup"},
                "spawn_cli::cost::pricing"
            ]
        }
    })];
    let active_answer = build(
        std::slice::from_ref(&active_mission),
        &json!([]),
        &Value::Null,
        &json!(blockers),
        5_000,
    );
    let active_row = &active_answer["missions"][0];
    assert_eq!(active_row["blocker"]["kind"], "main_red");
    assert_eq!(active_row["blocker"]["main"], red_main);
    assert_eq!(active_row["blocker"]["current_main"], red_main);
    assert_eq!(active_row["blocker"]["stale"], false);
    assert_eq!(active_row["blocker"]["failure_count"], 3);
    assert_eq!(
        active_row["blocker"]["failures"],
        json!([
            "spawn_core::fold::refold_matches",
            "spawn_cli::cost::pricing"
        ])
    );

    // After a newer successful deploy ships `newer_main`, the historical
    // `main_red` stays visible as stale on the mission.
    let deployments = vec![json!({
        "event": 500,
        "at_ms": 3_000,
        "ok": true,
        "head": newer_main,
        "by": "deploy",
        "reason": ""
    })];
    let stale_deploy_answer = build(
        std::slice::from_ref(&active_mission),
        &json!(deployments),
        &deployments[0],
        &json!(blockers),
        5_000,
    );
    let stale_deploy_row = &stale_deploy_answer["missions"][0];
    assert_eq!(stale_deploy_row["blocker"]["kind"], "main_red");
    assert_eq!(stale_deploy_row["blocker"]["stale"], true);
    assert_eq!(stale_deploy_row["blocker"]["main"], red_main);
    assert_eq!(stale_deploy_row["blocker"]["current_main"], newer_main);

    // Moving `mission.baseline` directly without a deploy also marks it stale,
    // and unmapped objectives carry both `"id"` and `"objective"`.
    let mut moved_mission = mission();
    moved_mission["baseline"] = json!(newer_main);
    moved_mission["features_file"] = Value::Null;
    // Empty mapping file simulated via missing non-spawn mapping wouldn't leave unmapped unless specs drop an objective;
    // test via a temporary mapping file covering only objective 1.
    let dir = std::env::temp_dir().join(format!("spawn-feature-unmapped-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let map_path = dir.join("partial.json");
    std::fs::write(
        &map_path,
        json!({"features": [{"id": "only-one", "title": "Only One", "sources": [{"kind": "objective", "objective": 1}]}]}).to_string(),
    )
    .expect("write partial mapping");
    moved_mission["features_file"] = json!(map_path.display().to_string());
    let stale_baseline_answer = build(
        std::slice::from_ref(&moved_mission),
        &json!([]),
        &Value::Null,
        &json!(blockers),
        5_000,
    );
    let stale_row = &stale_baseline_answer["missions"][0];
    assert_eq!(stale_row["blocker"]["stale"], true);
    assert_eq!(stale_row["blocker"]["current_main"], newer_main);
    let unmapped = stale_row["unmapped"].as_array().expect("unmapped array");
    assert_eq!(unmapped.len(), 4);
    assert_eq!(unmapped[0]["id"], 2);
    assert_eq!(unmapped[0]["objective"], 2);
    assert_eq!(unmapped[0]["title"], "Two");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `schema_version: 1` registry whose one domain owns `src/lib.rs`.
fn live_registry() -> String {
    json!({"schema_version": 1, "initiative_id": "demo",
           "boundary": {"project_name": "demo", "description": "all",
                        "included_categories": [], "exclusions": []},
           "features": [{"id": "domain-core", "title": "Core", "kind": "domain",
                         "parent": null, "summary": "the core", "files": ["src/lib.rs"],
                         "relations": []}]})
    .to_string()
}

/// A live snapshot that parses is the mission's mapping, named at main with
/// its head; an unparsable one, or a mission naming its own file, keeps the
/// map it had without one (fail-closed).
#[test]
fn a_live_snapshot_is_the_mapping_only_when_it_parses() {
    let mut row = mission();
    let head = "c".repeat(40);
    row["feature_map_live"] = json!({"head_commit": head, "registry": live_registry(),
                                     "registry_path": "docs/feature-map/registry.json"});
    let map = build(&[row.clone()], &json!([]), &Value::Null, &json!([]), 0);
    let mapped = &map["missions"][0];
    assert_eq!(
        mapped["mapping"],
        json!({"kind": "file", "path": "main:docs/feature-map/registry.json",
               "error": null, "live": true, "head": head})
    );
    assert_eq!(mapped["truth_supported"], true);
    assert_eq!(mapped["features"][0]["id"], "domain-core");
    assert_eq!(mapped["backlog_mode"], "local");

    row["feature_map_live"]["registry"] = json!("{not json");
    let map = build(&[row.clone()], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(map["missions"][0]["mapping"]["kind"], "objectives");
    assert_eq!(map["missions"][0]["mapping"]["live"], Value::Null);
    assert_eq!(map["missions"][0]["features"].as_array().unwrap().len(), 5);

    row["feature_map_live"]["registry"] = json!(live_registry());
    let mut default_reg = row.clone();
    default_reg["features_file"] = json!("/srv/controllers/spawn/docs/feature-map/registry.json");
    default_reg["backlog_error"] = json!("No such file or directory (os error 2)");
    let map = build(
        &[default_reg.clone()],
        &json!([]),
        &Value::Null,
        &json!([]),
        0,
    );
    assert_eq!(map["missions"][0]["mapping"]["live"], true);
    assert_eq!(map["missions"][0]["backlog_error"], Value::Null);
    assert_eq!(map["missions"][0]["backlog_mode"], "control_plane_registry");
    // A control plane with no mirror, before the backlog's first snapshot.
    default_reg["backlog_error"] = json!("/ws/m.git is not a mirror of its own (no HEAD file)");
    let map = build(&[default_reg], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(map["missions"][0]["backlog_error"], Value::Null);

    row["features_file"] = json!("/m/own-features.json");
    let map = build(&[row], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(map["missions"][0]["mapping"]["live"], Value::Null);
}

/// A registry relation's `note` (`FeatureRelation.note`, `null` or text) is
/// read as its label, so the live snapshot stays the mapping.
#[test]
fn a_live_snapshot_with_relation_notes_is_the_mapping() {
    let mut row = mission();
    let registry = json!({"schema_version": 1, "initiative_id": "demo",
           "boundary": {"project_name": "demo", "description": "all",
                        "included_categories": [], "exclusions": []},
           "features": [
               {"id": "domain-core", "title": "Core", "kind": "domain", "parent": null,
                "summary": "the core", "files": ["src/lib.rs"],
                "relations": [{"kind": "contains", "target": "cap-a", "note": null},
                              {"kind": "contains", "target": "cap-b", "note": " why "}]},
               {"id": "cap-a", "title": "A", "kind": "capability", "parent": "domain-core",
                "summary": "a", "files": [], "relations": []},
               {"id": "cap-b", "title": "B", "kind": "capability", "parent": "domain-core",
                "summary": "b", "files": [], "relations": []}]});
    row["feature_map_live"] = json!({"head_commit": "c".repeat(40),
                                     "registry": registry.to_string(),
                                     "registry_path": "docs/feature-map/registry.json"});
    let map = build(&[row], &json!([]), &Value::Null, &json!([]), 0);
    let mapped = &map["missions"][0];
    assert_eq!(mapped["mapping"]["live"], true, "{}", mapped["mapping"]);
    assert_eq!(mapped["mapping"]["error"], Value::Null);
    let core = mapped["features"].as_array().unwrap().iter();
    let core = core
        .clone()
        .find(|f| f["id"] == "domain-core")
        .expect("the domain");
    let label = |target: &str| {
        let relations = core["relations"].as_array().unwrap().iter();
        relations
            .clone()
            .find(|r| r["target"] == target)
            .expect("the relation")["label"]
            .clone()
    };
    assert_eq!(label("cap-a"), Value::Null);
    assert_eq!(label("cap-b"), "why", "{}", core["relations"]);
}

/// Through a real store: a review mission with a source and no objectives
/// is on the map, its backlog mode `none` and its capabilities the live
/// snapshot's, beside the deploy's build head.
#[test]
fn a_review_mission_maps_its_live_snapshot_through_the_store() {
    let schema = spawn_postgres::testing::TestSchema::new("feature_map_live");
    let store = schema.store();
    let review = store
        .mission_add("Project", &json!(["/m/project.git"]), "human")
        .expect("a review mission");
    store
        .deploy_record(&json!({"type": "deploy.finished", "ok": true,
                               "head": "d".repeat(40), "by": "landing", "reason": ""}))
        .expect("a deploy");
    let none = read_map(&store, Some(review), 50).expect("read_map");
    assert_eq!(none["missions"][0]["backlog_mode"], "none");
    assert_eq!(none["missions"][0]["backlog_error"], Value::Null);
    assert_eq!(none["missions"][0]["mapping"]["kind"], "objectives");
    assert_eq!(none["missions"][0]["truth_supported"], false);
    let registry = live_registry();
    store
        .feature_map_upsert(
            review,
            &"e".repeat(40),
            "docs/feature-map/registry.json",
            Some(&registry),
            &json!({}),
            true,
            None,
        )
        .expect("a snapshot");
    let map = read_map(&store, Some(review), 50).expect("read_map");
    let mapped = &map["missions"][0];
    assert_eq!(mapped["id"], review);
    assert_eq!(mapped["backlog_mode"], "none");
    assert_eq!(mapped["mapping"]["live"], true);
    assert_eq!(mapped["mapping"]["head"], "e".repeat(40));
    assert_eq!(mapped["features"][0]["id"], "domain-core");
    assert_eq!(map["server_build_head"], "d".repeat(40));
}

/// Spawn's own deploy anchors only a Spawn mission: another project's
/// capability stays `verified` on its own proof (never `live` on Spawn's
/// deploy), and its red main is judged against its own baseline, never
/// marked stale because Spawn deployed something newer.
#[test]
fn the_spawn_deploy_anchor_never_scopes_another_project() {
    let head = "d".repeat(40);
    let red_main = "e".repeat(40);
    let dir = std::env::temp_dir().join(format!(
        "spawn-anchor-scope-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let reg_path = dir.join("registry.json");
    let registry = json!({"schema_version": 1, "features": [
        {"id": "cap-engine", "title": "Engine", "kind": "capability", "summary": "runs",
         "verification": {"check": {"kind": "check", "name": "tests"}}}]});
    std::fs::write(&reg_path, registry.to_string()).expect("write registry");
    let row = |id: i64, source: &str| {
        let mut row = mission();
        row["id"] = json!(id);
        row["sources"] = json!([source]);
        row["baseline"] = json!(red_main);
        row["features_file"] = json!(reg_path.display().to_string());
        row["objectives"] = json!([{"id": 7, "title": "Engine", "status": "open",
            "landings": [], "solved_on_base": null, "feature": "cap-engine"}]);
        row
    };
    let missions = [
        row(4, "https://github.com/thinkseek/spawn.git"),
        row(5, "https://github.com/thinkseek/langlogic.git"),
    ];
    let proof = |task_id| SingleTruthContext {
        verified_tasks: vec![VerifiedTaskProof {
            task_id,
            objective: Some(7),
            changed_files_set: std::collections::BTreeSet::new(),
            commit: head.clone(),
            proof_hash: "c".repeat(64),
        }],
        ..Default::default()
    };
    let truths = std::collections::BTreeMap::from([(4, proof(70)), (5, proof(71))]);
    let anchor = json!({"event": 9, "at_ms": 3_000, "ok": true, "head": head});
    let blocker = |id| {
        json!({"id": id, "halt": null, "paused": null, "main_red": {
        "scenario": "tests", "main": red_main, "since_ms": 1_000, "red_ms": 2_000,
        "probed_ms": null, "failures": []}})
    };
    let map = build_with_fallback(
        &missions,
        &json!([anchor]),
        &anchor,
        &json!([blocker(4), blocker(5)]),
        None,
        None,
        &truths,
        0,
    );
    let _ = std::fs::remove_dir_all(&dir);
    let (spawn, other) = (&map["missions"][0], &map["missions"][1]);
    assert_eq!(
        spawn["features"][0]["single_truth"]["kind"], "live",
        "{spawn}"
    );
    assert_eq!(spawn["features"][0]["single_truth"]["deploy_event"], 9);
    assert_eq!(spawn["blocker"]["stale"], true, "{spawn}");
    assert_eq!(
        other["features"][0]["single_truth"]["kind"], "verified",
        "{other}"
    );
    assert!(
        other["features"][0]["single_truth"]
            .get("deploy_event")
            .is_none()
    );
    assert_eq!(other["blocker"]["stale"], false, "{other}");
    assert_eq!(other["blocker"]["current_main"], red_main);
}
