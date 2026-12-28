//! Feature-map store contract matrix (`crates/spawn-postgres/src/features.rs`): deploy facts &
//! live anchor beyond 50 failures, mission blockers (halt/pause/red main), `objectives.features`
//! validation, feature/source missions, live map rows & backlog, attestations, and runtime probes.

use serde_json::{Value, json};
use spawn_postgres::{FeatureMapUpsert, FeatureRuntimeProbe, PostgresStore};

mod common;
use common::{admin, store};

fn deploy(store: &PostgresStore, head: &str, ok: bool) -> i64 {
    store
        .deploy_record(&json!({"type": "deploy.finished", "ok": ok, "head": head, "by": "landing", "reason": if ok { "" } else { "the build" }}))
        .unwrap()
}

#[test]
fn deploy_facts_live_anchor_and_mission_blockers() {
    let (store, schema) = store("features_deploys_blockers");
    let mut client = admin(&schema);

    assert_eq!(store.deploy_facts(50).unwrap(), json!([]));
    assert_eq!(store.live_deploy_fact().unwrap(), Value::Null);
    let ok_ev = deploy(&store, &"a".repeat(40), true);
    let last_fail = (0..60)
        .map(|_| deploy(&store, &"b".repeat(40), false))
        .last()
        .unwrap();
    let win = store.deploy_facts(50).unwrap();
    let rows = win.as_array().unwrap();
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0]["event"], last_fail);
    assert!(rows.iter().all(|r| r["ok"] == false));
    assert_eq!(store.deploy_facts(1).unwrap().as_array().unwrap().len(), 1);
    let anchor = store.live_deploy_fact().unwrap();
    assert_eq!(
        (&anchor["event"], &anchor["ok"], &anchor["head"]),
        (&json!(ok_ev), &json!(true), &json!("a".repeat(40)))
    );

    // Halt, pause, red main blockers.
    for (id, src) in [(1, "/m/s1.git"), (2, "/m/s2.git"), (3, "/m/s3.git")] {
        client.query_one("select spawn_control_record($1)", &[&json!({"type": "mission.added", "id": id, "text": format!("m{id}"), "origin": "human", "sources": [src]})]).unwrap();
    }
    client
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "mission.halted", "id": 1, "reason": "gate rejected three"})],
        )
        .unwrap();
    let pause = store.mission_pause(2, Some("owner hold")).unwrap();
    client.execute("insert into mission_source_reds (source, event, main, scenario, failures, since_ms, red_ms, tasks) values ('/m/s3.git', 9, $1, '137.sh', $2, 10, 20, '[]')", &[&"c".repeat(40), &json!(["refold"])]).unwrap();

    let blockers = store.mission_blockers().unwrap();
    let by_id = |id: i64| {
        blockers
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(by_id(1)["halt"]["reason"], "gate rejected three");
    assert_eq!(
        (&by_id(2)["paused"]["event"], &by_id(2)["paused"]["reason"]),
        (&json!(pause), &json!("owner hold"))
    );
    assert_eq!(
        (
            &by_id(3)["main_red"]["scenario"],
            &by_id(3)["main_red"]["failures"],
            &by_id(3)["halt"]
        ),
        (&json!("137.sh"), &json!(["refold"]), &Value::Null)
    );
}

#[test]
fn feature_settings_missions_source_projections_and_moves() {
    let (store, _schema) = store("features_missions");
    let (shared, other) = ("/m/shared.git", "/m/other.git");

    let obj = store.mission_add("RSI", &json!([shared]), "human").unwrap();
    let cfg =
        json!({"backlog": "/m/backlog", "resident": "rsi", "features": "/m/rsi/features.json"});
    store
        .mission_configure(obj, Some("/m/gate"), "gate", None, Some(&cfg), &[])
        .unwrap();
    assert_eq!(
        store.objective_missions().unwrap()[0]["objectives"]["features"],
        "/m/rsi/features.json"
    );

    let rel = json!({"backlog": "/m/backlog", "resident": "rsi", "features": "features.json"});
    assert!(
        store
            .mission_configure(obj, Some("/m/gate"), "gate", None, Some(&rel), &[])
            .unwrap_err()
            .to_string()
            .contains("absolute path")
    );
    let cleared = store
        .mission_reconfigure(obj, &json!({"objectives": {"features": null}}))
        .unwrap();
    assert!(cleared["after"]["objectives"].get("features").is_none());

    let rev = store
        .mission_add("Project", &json!([shared, other]), "human")
        .unwrap();
    store
        .mission_add("Other", &json!([other, shared]), "human")
        .unwrap();
    store.mission_add("Talk", &json!([]), "human").unwrap();
    let ids = |v: Value| {
        v.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(store.objective_missions().unwrap()), [obj]);
    let fm = store.feature_missions().unwrap();
    assert_eq!(ids(fm.clone())[..2], [obj, rev]);
    assert_eq!(fm[0], store.objective_missions().unwrap()[0]);

    // Closed sibling still appears in source_missions lean projection; exclude list filters.
    store.mission_close(rev, "done", "shipped").unwrap();
    let sm = store.source_missions(&[shared], &[]).unwrap();
    assert_eq!(ids(sm.clone()), [obj, rev]);
    for row in sm.as_array().unwrap() {
        assert_eq!(
            row.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["id", "sources", "tasks"]
        );
    }
    assert_eq!(
        ids(store.source_missions(&[shared], &[obj]).unwrap()),
        [rev]
    );
    assert_eq!(
        store.source_missions(&[shared], &[obj, rev]).unwrap(),
        json!([])
    );

    // Source move transitions oldest-first per source.
    let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    store.source_moved(shared, &a, &b).unwrap();
    store.source_moved(other, &a, &c).unwrap();
    store.source_moved(shared, &b, &c).unwrap();
    let moves = store
        .source_moved_transitions(&[shared, "/m/none.git"])
        .unwrap();
    assert_eq!(moves.keys().collect::<Vec<_>>(), [shared]);
    let edges: Vec<_> = moves[shared]
        .iter()
        .map(|e| (e.from.as_str(), e.to.as_str()))
        .collect();
    assert_eq!(edges, [(a.as_str(), b.as_str()), (b.as_str(), c.as_str())]);
    assert!(moves[shared][0].session_seq < moves[shared][1].session_seq);
}

#[test]
fn live_feature_map_rows_backlog_attestations_and_runtime_probes() {
    let (store, _schema) = store("features_rows_probes");
    let path = "docs/feature-map/registry.json";
    let (h1, h2, h3) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));

    assert_eq!(store.feature_map_rows().unwrap(), json!({}));
    let counts = json!({"in_scope": 2, "unassociated_wild": 2, "stale_references": 0});
    let backlog =
        json!({"path": "rsi/backlog", "files": [{"path": "rsi/backlog/1.json", "text": "é\n"}]});
    let map = FeatureMapUpsert {
        mission: 9,
        head: &h1,
        path,
        registry: None,
        counts: &counts,
        clean: false,
        backlog: Some(&backlog),
    };
    store.feature_map_upsert(&map).unwrap();
    store
        .feature_map_sync_mark(9, Some(&h1), Some(77), 2)
        .unwrap();
    let map = FeatureMapUpsert {
        head: &h2,
        registry: Some("{}"),
        backlog: None,
        ..map
    };
    store.feature_map_upsert(&map).unwrap();
    let row = &store.feature_map_rows().unwrap()["9"];
    assert_eq!(
        (
            &row["head_commit"],
            &row["sync_attempts"],
            &row["sync_task"],
            &row["backlog"]
        ),
        (&json!(h2), &json!(2), &json!(77), &Value::Null)
    );

    let counts = json!({});
    store
        .feature_map_upsert(&FeatureMapUpsert {
            head: &h3,
            counts: &counts,
            clean: true,
            backlog: Some(&backlog),
            ..map
        })
        .unwrap();
    let row = &store.feature_map_rows().unwrap()["9"];
    assert_eq!(
        (&row["sync_attempts"], &row["sync_task"], &row["backlog"]),
        (&json!(0), &json!(77), &backlog)
    );
    store.feature_map_sync_mark(9, None, None, 0).unwrap();
    assert_eq!(
        store.feature_map_rows().unwrap()["9"]["sync_task"],
        Value::Null
    );

    // Attestations keyed by (mission, commit, signer), with legacy signer='' compatibility.
    assert_multi_signer_attestations(&store, &h1);

    // Runtime probes upsert and read back.
    assert_eq!(store.feature_runtime_probes_get(&[9]).unwrap(), json!([]));
    let probe = FeatureRuntimeProbe {
        mission_id: 9,
        target_kind: "route",
        target: "/api/features",
        commit: &h1,
        status: "healthy",
        source: "http_probe",
        detail: Some("200 OK"),
        observed_at_ms: 10_000,
        expires_at_ms: 70_000,
    };
    assert_eq!(store.feature_runtime_probe_upsert(&probe).unwrap(), 1);
    store
        .feature_runtime_probe_upsert(&FeatureRuntimeProbe {
            status: "red",
            observed_at_ms: 20_000,
            ..probe
        })
        .unwrap();
    let rows = store.feature_runtime_probes_get(&[9]).unwrap();
    assert_eq!(
        (
            rows.as_array().unwrap().len(),
            &rows[0]["status"],
            &rows[0]["observed_at_ms"]
        ),
        (1, &json!("red"), &json!(20_000))
    );
    assert_eq!(store.feature_runtime_probes_get(&[10]).unwrap(), json!([]));
}

fn assert_multi_signer_attestations(store: &PostgresStore, commit: &str) {
    assert_eq!(
        store
            .feature_attestation_get_for_signer(9, commit, "")
            .unwrap(),
        None
    );
    assert!(
        store
            .feature_attestations_list(9, commit)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .feature_attestation_upsert_for_signer(9, commit, "", "s1", "sig1")
            .unwrap(),
        1
    );
    store
        .feature_attestation_upsert_for_signer(9, commit, "", "s2", "sig2")
        .unwrap();
    let att = store
        .feature_attestation_get_for_signer(9, commit, "")
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            att["statement"].as_str(),
            att["signature"].as_str(),
            att["signer"].as_str()
        ),
        (Some("s2"), Some("sig2"), Some(""))
    );
    assert_eq!(
        store
            .feature_attestation_get_for_signer(10, commit, "")
            .unwrap(),
        None
    );

    assert_eq!(
        store
            .feature_attestation_upsert_for_signer(9, commit, "orb-gate", "s-orb", "sig-orb")
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .feature_attestation_upsert_for_signer(9, commit, "n252-gate", "s-n252", "sig-n252")
            .unwrap(),
        1
    );
    store
        .feature_attestation_upsert_for_signer(9, commit, "n252-gate", "s-n252-v2", "sig-n252-v2")
        .unwrap();
    let n252 = store
        .feature_attestation_get_for_signer(9, commit, "n252-gate")
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            n252["statement"].as_str(),
            n252["signature"].as_str(),
            n252["signer"].as_str()
        ),
        (Some("s-n252-v2"), Some("sig-n252-v2"), Some("n252-gate"))
    );
    assert_eq!(
        store
            .feature_attestation_get_for_signer(9, commit, "missing")
            .unwrap(),
        None
    );
    let listed = store.feature_attestations_list(9, commit).unwrap();
    let signers: Vec<Option<&str>> = listed.iter().map(|r| r["signer"].as_str()).collect();
    assert_eq!(signers, vec![Some(""), Some("n252-gate"), Some("orb-gate")]);
    assert_eq!(listed[1]["statement"].as_str(), Some("s-n252-v2"));
    assert_eq!(listed[2]["statement"].as_str(), Some("s-orb"));
    assert!(
        store
            .feature_attestations_list(10, commit)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn objective_outcomes_for_batches_multiple_missions_with_exact_parity() {
    let (store, schema) = store("features_objective_outcomes_for");
    let mut client = admin(&schema);
    assert_eq!(store.objective_outcomes_for(&[]).unwrap(), json!({}));

    let m1 = store.mission_add("M1", &json!([]), "human").unwrap();
    let m2 = store.mission_add("M2", &json!([]), "human").unwrap();
    let m3 = store.mission_add("M3", &json!([]), "human").unwrap();
    for rec in [
        json!({"type": "task.assigned", "id": 101, "mission_id": m1, "kind": "ephemeral", "agent_id": "agent_w_101", "session_id": "session_w_101", "brief": "obj 1", "created_by": "human", "objective": 1, "model": "default"}),
        json!({"type": "task.assigned", "id": 102, "mission_id": m2, "kind": "ephemeral", "agent_id": "agent_w_102", "session_id": "session_w_102", "brief": "obj 2", "created_by": "human", "objective": 2, "model": "default"}),
        json!({"type": "task.gated", "id": 101, "verdict": "accepted"}),
        json!({"type": "task.cancelled", "id": 101, "yielded": true, "reason": "done"}),
        json!({"type": "task.over_budget", "id": 102, "budget": 100}),
    ] {
        client
            .query_one("select spawn_control_record($1)", &[&rec])
            .unwrap();
    }

    let batched = store.objective_outcomes_for(&[m1, m2, m3]).unwrap();
    assert_eq!(
        batched[m1.to_string()],
        store.objective_outcomes(m1).unwrap()
    );
    assert_eq!(
        batched[m2.to_string()],
        store.objective_outcomes(m2).unwrap()
    );
    assert_eq!(batched.get(m3.to_string()), None);
    assert_eq!(batched[m1.to_string()].as_array().unwrap().len(), 2);
    assert_eq!(batched[m2.to_string()].as_array().unwrap().len(), 1);
}

#[test]
fn feature_missions_project_gate_gap_squash_landed_commit_and_monotonic_probes() {
    let (store, _schema) = store("features_gap_squash_probes");
    let src = "/m/proof-chain.git";
    let m = store.mission_add("Proof", &json!([src]), "human").unwrap();
    store
        .mission_configure(m, Some("/s"), "gate", None, None, &[])
        .unwrap();

    // 1. Reported task with `gate_evidence_gap` exposes `{event, missing, at_ms}`.
    let t_gap = store
        .task_assign(m, "ephemeral", "w1", "gap task", "default")
        .unwrap();
    store.task_delivered(t_gap, 1).unwrap();
    assert!(store.task_reported(t_gap, "done").unwrap());
    let missing = "gate verdict lacks verified test evidence for Test(cargo test)";
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t_gap, "revision": 0, "verdict": "host_fault",
            "base": "1".repeat(40), "evidence": "gate_evidence_gap",
            "missing_evidence": missing, "reason": missing, "backoff_ms": 1_000, "escalate": false
        }))
        .unwrap();

    // 2. Landed task whose `task.landed.to` differs from `task.candidate` (Squash).
    let (cand, squash) = ("a".repeat(40), "b".repeat(40));
    let t_sq = store
        .task_assign(m, "ephemeral", "w2", "squash task", "default")
        .unwrap();
    store.task_delivered(t_sq, 2).unwrap();
    assert!(store.task_reported(t_sq, "done").unwrap());
    store
        .integrator_record(&json!({
            "type": "task.gated", "id": t_sq, "revision": 0, "verdict": "accepted",
            "base": "1".repeat(40), "candidate": cand
        }))
        .unwrap();
    store
        .integrator_record(&json!({
            "type": "task.landed", "id": t_sq, "from": "1".repeat(40), "to": squash
        }))
        .unwrap();

    let rows = store.feature_missions_for(Some(m)).unwrap();
    let tasks = rows[0]["tasks"].as_array().unwrap();
    let gap_row = tasks.iter().find(|t| t["id"] == t_gap).unwrap();
    assert_eq!(gap_row["gate_gap"]["missing"], missing);
    assert!(gap_row["gate_gap"]["event"].is_i64());
    assert!(gap_row["gate_gap"]["at_ms"].is_i64());
    let sq_row = tasks.iter().find(|t| t["id"] == t_sq).unwrap();
    assert_eq!(sq_row["candidate"], cand);
    assert_eq!(sq_row["landed_commit"], squash);

    // 3. Monotonic runtime probe upsert: older rejected, same-ts red beats healthy, healthy cannot overwrite red.
    let probe = |status: &'static str, ts: i64| FeatureRuntimeProbe {
        mission_id: m,
        target_kind: "route",
        target: "/api/features/truth",
        commit: &squash,
        status,
        source: "probe",
        detail: None,
        observed_at_ms: ts,
        expires_at_ms: ts + 60_000,
    };
    assert_eq!(
        store
            .feature_runtime_probe_upsert(&probe("healthy", 2_000))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .feature_runtime_probe_upsert(&probe("red", 1_999))
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .feature_runtime_probe_upsert(&probe("red", 2_000))
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .feature_runtime_probe_upsert(&probe("healthy", 2_000))
            .unwrap(),
        0
    );
    assert_eq!(
        store
            .feature_runtime_probe_upsert(&probe("healthy", 2_001))
            .unwrap(),
        1
    );
    let got = store.feature_runtime_probes_get(&[m]).unwrap();
    assert_eq!(
        (&got[0]["status"], &got[0]["observed_at_ms"]),
        (&json!("healthy"), &json!(2_001))
    );
}
