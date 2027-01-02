//! Feature sync tests against real PG and bare sources (I1-I8 guards,
//! relative backlog snapshots, and fail-closed ungated registry landing).

use std::path::PathBuf;

use serde_json::{Value, json};
use spawn_postgres::testing::TestSchema;
use spawn_postgres::{FeatureMapUpsert, PostgresStore};

use super::{REGISTRY, sync_source};
use crate::sources::test_git;
use crate::test_scratch::TestScratch;

struct Repo {
    _dir: TestScratch,
    work: String,
    bare: String,
}

impl Repo {
    fn new(case: &str) -> Self {
        let dir = TestScratch::new("feature-sync", case);
        let (work, bare) = (
            dir.join("work").display().to_string(),
            dir.join("source.git").display().to_string(),
        );
        test_git(&["init", "-q", "-b", "main", &work]).unwrap();
        test_git(&["init", "-q", "--bare", "-b", "main", &bare]).unwrap();
        Self {
            _dir: dir,
            work,
            bare,
        }
    }
    fn commit(&self, files: &[(&str, &str)], to: &str) -> String {
        for (path, text) in files {
            let p = PathBuf::from(&self.work).join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        test_git(&["-C", &self.work, "add", "-A"]).unwrap();
        test_git(&["-C", &self.work, "commit", "-q", "-m", "change"]).unwrap();
        test_git(&[
            "-C",
            &self.work,
            "push",
            "-q",
            &self.bare,
            &format!("HEAD:refs/heads/{to}"),
        ])
        .unwrap();
        test_git(&["-C", &self.work, "rev-parse", "HEAD"]).unwrap()
    }
    fn reset(&self, rev: &str) {
        test_git(&["-C", &self.work, "reset", "-q", "--hard", rev]).unwrap();
    }
    fn main(&self) -> String {
        test_git(&["--git-dir", &self.bare, "rev-parse", "refs/heads/main"]).unwrap()
    }
}

fn stale_map(store: &PostgresStore, mission: i64, head: &str) {
    store
        .feature_map_upsert(&FeatureMapUpsert {
            mission,
            head,
            path: REGISTRY,
            registry: None,
            counts: &json!({}),
            clean: false,
            backlog: None,
        })
        .unwrap();
}

fn registry(files: &[&str]) -> String {
    json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "demo", "description": "all", "included_categories": [], "exclusions": []},
        "features": [{"id": "domain-core", "title": "Core", "kind": "domain", "parent": null,
            "summary": "the core", "files": files, "relations": [],
            "provenance": {"objectives": [], "tasks": [], "agents": [], "commits": [], "tests": [], "deploys": [], "artifacts": [], "discussions": []}}]
    })
    .to_string()
}

fn mission(store: &PostgresStore, id: i64) -> Value {
    store
        .feature_missions()
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .cloned()
        .unwrap()
}
fn row(store: &PostgresStore, id: i64) -> Value {
    store.feature_map_rows().unwrap()[id.to_string()].clone()
}
fn tasks(store: &PostgresStore, id: i64) -> usize {
    mission(store, id)["tasks"].as_array().unwrap().len()
}
fn sync(store: &PostgresStore, repo: &Repo, m: &Value, r: &Value, blocked: bool) {
    sync_source(store, &repo.bare, &[(m.clone(), r.clone(), blocked)]).unwrap();
}
fn admin(schema: &TestSchema) -> postgres::Client {
    let mut c = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
    c.batch_execute(&format!("set search_path to {}", schema.name()))
        .unwrap();
    c
}
fn pending(
    store: &PostgresStore,
    id: i64,
    agent: &str,
    gate: Value,
    base: &str,
    at: &str,
) -> (Value, Value) {
    let mut m = mission(store, id);
    m["gate"] = gate;
    m["tasks"] = json!([{"id": 7, "state": "accepted", "agent_id": agent}]);
    stale_map(store, id, base);
    store
        .feature_map_sync_mark(id, Some(at), Some(7), 1)
        .unwrap();
    (m, row(store, id))
}

#[test]
fn dispatch_guards_and_empty_or_blocked_contract() {
    let schema = TestSchema::new("feature_sync_dispatch");
    let store = schema.store();
    let repo = Repo::new("dispatch");
    let first = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let id = store
        .mission_add("demo", &json!([repo.bare]), "human")
        .unwrap();
    sync(&store, &repo, &mission(&store, id), &Value::Null, false);
    let synced = row(&store, id);
    assert_eq!(
        (
            &synced["head_commit"],
            &synced["registry"],
            &synced["counts"]["in_scope"],
            &synced["counts"]["unassociated_wild"],
            &synced["sync_commit"],
            &synced["sync_attempts"]
        ),
        (
            &json!(first),
            &Value::Null,
            &json!(1),
            &json!(1),
            &json!(first),
            &json!(1)
        )
    );
    let task = synced["sync_task"].as_i64().unwrap();
    let assigned = mission(&store, id);
    assert_eq!(
        (&assigned["tasks"][0]["id"], &assigned["tasks"][0]["kind"]),
        (&json!(task), &json!("ephemeral"))
    );
    assert!(
        assigned["tasks"][0]["brief"]
            .as_str()
            .unwrap()
            .contains(REGISTRY)
    );

    // Steady (I1), in-flight move (I2), already-dispatched head (I1), stuck cap alert (I4), clean reset (I3).
    sync(&store, &repo, &assigned, &synced, false);
    assert_eq!(tasks(&store, id), 1);
    let second = repo.commit(&[("src/b.rs", "pub fn b() {}\n")], "main");
    sync(&store, &repo, &assigned, &synced, false);
    assert_eq!(
        (
            tasks(&store, id),
            &row(&store, id)["head_commit"],
            &row(&store, id)["counts"]["unassociated_wild"]
        ),
        (1, &json!(second), &json!(2))
    );
    sync(
        &store,
        &repo,
        &assigned,
        &json!({"head_commit": first, "sync_commit": second, "sync_attempts": 1}),
        false,
    );
    assert_eq!(tasks(&store, id), 1);
    let stuck = json!({"head_commit": first, "sync_commit": first, "sync_attempts": 3});
    sync(&store, &repo, &assigned, &stuck, false);
    sync(&store, &repo, &assigned, &stuck, false);
    assert_eq!(tasks(&store, id), 1);
    let alerts: i64 = admin(&schema)
        .query_one(
            "select count(*) from spawn_alerts where kind = 'feature_map_sync_stuck'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(alerts, 1);

    store
        .feature_map_sync_mark(id, Some(&second), None, 3)
        .unwrap();
    let clean = repo.commit(
        &[(REGISTRY, &registry(&["src/lib.rs", "src/b.rs", REGISTRY]))],
        "main",
    );
    sync(&store, &repo, &assigned, &row(&store, id), false);
    let reset = row(&store, id);
    assert_eq!(
        (
            &reset["head_commit"],
            &reset["sync_attempts"],
            &reset["counts"]["unassociated_wild"],
            tasks(&store, id)
        ),
        (&json!(clean), &json!(0), &json!(0), 1)
    );
    assert!(reset["registry"].as_str().unwrap().contains("domain-core"));
}

#[test]
fn empty_or_blocked_mission_snapshots_without_dispatching() {
    let schema = TestSchema::new("feature_sync_guards");
    let store = schema.store();
    // I5 (nothing in scope) and I6 (blocked mission) snapshot without dispatching.
    let empty = Repo::new("empty");
    let head = empty.commit(&[("target/out.bin", "built")], "main");
    let eid = store
        .mission_add("empty", &json!([empty.bare]), "human")
        .unwrap();
    sync(&store, &empty, &mission(&store, eid), &Value::Null, false);
    assert_eq!(
        (
            &row(&store, eid)["head_commit"],
            &row(&store, eid)["counts"]["in_scope"],
            tasks(&store, eid)
        ),
        (&json!(head), &json!(0), 0)
    );

    let code = Repo::new("blocked");
    code.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let bid = store
        .mission_add("blocked", &json!([code.bare]), "human")
        .unwrap();
    sync(&store, &code, &mission(&store, bid), &Value::Null, true);
    assert_eq!(
        (
            &row(&store, bid)["counts"]["unassociated_wild"],
            &row(&store, bid)["sync_task"],
            tasks(&store, bid)
        ),
        (&json!(1), &Value::Null, 0)
    );
}

#[test]
fn ungated_landing_and_source_moved_contract() {
    let schema = TestSchema::new("feature_sync_land");
    let store = schema.store();
    let repo = Repo::new("land");
    let base = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let id = store
        .mission_add("review", &json!([repo.bare]), "human")
        .unwrap();
    let mut client = admin(&schema);
    client
        .execute(
            "update mission_missions set baseline = $1 where id = $2",
            &[&base, &id],
        )
        .unwrap();
    let good = registry(&["src/lib.rs", REGISTRY]);

    // Branch touching code too -> refused, task cleared.
    repo.commit(
        &[(REGISTRY, &good), ("src/lib.rs", "pub fn x() {}\n")],
        "spawn/wide",
    );
    let (m, r) = pending(&store, id, "wide", Value::Null, &base, &base);
    sync(&store, &repo, &m, &r, false);
    assert_eq!(
        (repo.main(), row(&store, id)["sync_task"].clone()),
        (base.clone(), Value::Null)
    );

    // Unparsable registry -> refused.
    repo.reset(&base);
    repo.commit(&[(REGISTRY, "{not json")], "spawn/broken");
    let (m, r) = pending(&store, id, "broken", Value::Null, &base, &base);
    sync(&store, &repo, &m, &r, false);
    assert_eq!(repo.main(), base);

    // Gated mission stays pending for its gate.
    repo.reset(&base);
    let branch = repo.commit(&[(REGISTRY, &good)], "spawn/narrow");
    let (m, r) = pending(&store, id, "narrow", json!("/g"), &base, &base);
    sync(&store, &repo, &m, &r, false);
    assert_eq!(
        (repo.main(), row(&store, id)["sync_task"].clone()),
        (base.clone(), json!(7))
    );

    // Ungated registry-only branch lands, records source.moved, and advances baseline without halt.
    let mut ungated = m;
    ungated["gate"] = Value::Null;
    sync(&store, &repo, &ungated, &row(&store, id), false);
    let landed = repo.main();
    assert_ne!(landed, base);
    assert_eq!(
        test_git(&["--git-dir", &repo.bare, "rev-parse", &format!("{landed}^@")]).unwrap(),
        format!("{base}\n{branch}")
    );
    let after = row(&store, id);
    assert_eq!(
        (
            &after["head_commit"],
            &after["sync_task"],
            &after["counts"]["unassociated_wild"],
            &after["sync_attempts"]
        ),
        (&json!(landed), &Value::Null, &json!(0), &json!(0))
    );
    let moved: Vec<Value> = client
        .query("select kind -> 'detail' -> 'record' from spawn_events where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'source.moved'", &[])
        .unwrap()
        .iter()
        .map(|rec| rec.get(0))
        .collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(
        (
            &moved[0]["source"],
            &moved[0]["from"],
            &moved[0]["to"],
            &moved[0]["missions"]
        ),
        (
            &json!(repo.bare),
            &json!(base),
            &json!(landed),
            &json!([id.to_string()])
        )
    );
    let now = client
        .query_one(
            "select baseline, halted from mission_missions where id = $1",
            &[&id],
        )
        .unwrap();
    assert_eq!(
        (
            now.get::<_, Option<String>>(0),
            now.get::<_, Option<String>>(1)
        ),
        (Some(landed), None)
    );
}

#[test]
fn shared_source_and_stale_sync_contract() {
    let schema = TestSchema::new("feature_sync_shared_stale");
    let store = schema.store();
    let repo = Repo::new("shared");
    let head = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let review = store
        .mission_add("review", &json!([repo.bare]), "human")
        .unwrap();
    let gate = store
        .mission_add("gate", &json!([repo.bare]), "human")
        .unwrap();
    let both = |gate_blocked: bool| {
        let mut gm = mission(&store, gate);
        gm["gate"] = json!("/g");
        sync_source(
            &store,
            &repo.bare,
            &[
                (mission(&store, review), row(&store, review), false),
                (gm, row(&store, gate), gate_blocked),
            ],
        )
        .unwrap();
    };
    both(true);
    assert_eq!(
        (
            tasks(&store, review),
            tasks(&store, gate),
            &row(&store, review)["head_commit"],
            &row(&store, gate)["head_commit"]
        ),
        (0, 0, &json!(head), &json!(head))
    );
    stale_map(&store, gate, &"0".repeat(40));
    both(false);
    assert_eq!((tasks(&store, review), tasks(&store, gate)), (0, 1));
    assert!(
        row(&store, gate)["sync_task"].is_i64() && row(&store, review)["sync_task"] == Value::Null
    );
    let next = repo.commit(&[("src/b.rs", "pub fn b() {}\n")], "main");
    both(false);
    assert_eq!(
        (
            tasks(&store, review),
            tasks(&store, gate),
            &row(&store, review)["head_commit"]
        ),
        (0, 1, &json!(next))
    );

    // Stale sync branch never clobbers a newer or already-clean main.
    let srepo = Repo::new("stale");
    let base = srepo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let sid = store
        .mission_add("stale", &json!([srepo.bare]), "human")
        .unwrap();
    srepo.commit(
        &[(REGISTRY, &registry(&["src/lib.rs", REGISTRY]))],
        "spawn/late",
    );
    srepo.reset(&base);
    let moved = srepo.commit(&[("src/b.rs", "pub fn b() {}\n")], "main");

    let (m, r) = pending(&store, sid, "late", Value::Null, &base, &base);
    sync(&store, &srepo, &m, &r, false);
    assert_eq!(srepo.main(), moved);
    assert!(row(&store, sid)["sync_task"] != 7 && row(&store, sid)["sync_commit"] == moved);

    let (m, r) = pending(&store, sid, "late", Value::Null, &moved, &moved);
    sync(&store, &srepo, &m, &r, false);
    assert_eq!(srepo.main(), moved);

    let clean = srepo.commit(
        &[(REGISTRY, &registry(&["src/lib.rs", "src/b.rs", REGISTRY]))],
        "main",
    );
    let (m, r) = pending(&store, sid, "late", Value::Null, &clean, &clean);
    sync(&store, &srepo, &m, &r, false);
    assert_eq!(
        (srepo.main(), row(&store, sid)["sync_task"].clone()),
        (clean, Value::Null)
    );
}

#[test]
fn relative_backlog_owner_and_snapshot_contract() {
    let schema = TestSchema::new("feature_sync_backlog");
    let store = schema.store();
    let repo = Repo::new("objective-owner");
    let head = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");

    let external = store
        .mission_add("rsi", &json!([repo.bare]), "human")
        .unwrap();
    let mut rsi = mission(&store, external);
    rsi["objectives"] = json!({"backlog": "/controller/backlog", "resident": "improver"});
    sync(&store, &repo, &rsi, &Value::Null, false);
    assert_eq!(
        (
            tasks(&store, external),
            &row(&store, external)["head_commit"],
            &row(&store, external)["sync_task"]
        ),
        (0, &json!(head), &Value::Null)
    );

    let project = store
        .mission_add("project", &json!([repo.bare]), "human")
        .unwrap();
    let mut core = mission(&store, project);
    core["objectives"] = json!({"backlog": "docs/feature-map/backlog/core/", "resident": "core"});
    sync_source(
        &store,
        &repo.bare,
        &[
            (rsi, row(&store, external), false),
            (core, row(&store, project), false),
        ],
    )
    .unwrap();
    assert_eq!((tasks(&store, external), tasks(&store, project)), (0, 1));
    assert!(row(&store, project)["sync_task"].is_i64());

    // Relative backlog snapshotted once even when head did not move.
    let brepo = Repo::new("backlog");
    let obj = r#"{"id": 1, "prompt": "do it"}"#;
    let bhead = brepo.commit(
        &[
            ("src/lib.rs", "pub fn a() {}\n"),
            ("rsi/backlog/001.json", obj),
            ("rsi/backlog/notes.md", "not a task"),
        ],
        "main",
    );
    let bid = store
        .mission_add("objective", &json!([brepo.bare]), "human")
        .unwrap();
    let mut bm = mission(&store, bid);
    bm["objectives"] = json!({"backlog": "rsi/backlog/"});
    stale_map(&store, bid, &bhead);
    store
        .feature_map_sync_mark(bid, Some(&bhead), None, 1)
        .unwrap();
    sync(&store, &brepo, &bm, &row(&store, bid), false);
    let snapped = row(&store, bid);
    assert_eq!(
        snapped["backlog"],
        json!({"path": "rsi/backlog", "files": [{"path": "rsi/backlog/001.json", "text": obj}]})
    );
    assert_eq!(
        (&snapped["head_commit"], tasks(&store, bid)),
        (&json!(bhead), 0)
    );
    sync(
        &store,
        &brepo,
        &bm,
        &store.feature_sync_rows().unwrap()[bid.to_string()],
        false,
    );
    assert_eq!(row(&store, bid)["updated_at_ms"], snapped["updated_at_ms"]);
}

#[test]
fn invalid_relations_and_orphans_are_not_clean_and_refused_on_land() {
    let schema = TestSchema::new("feature_sync_invalid_rel");
    let store = schema.store();
    let repo = Repo::new("invalid-rel");
    let bad_reg = json!({
        "schema_version": 1, "initiative_id": "demo",
        "boundary": {"project_name": "demo", "description": "all", "included_categories": [], "exclusions": []},
        "features": [{
            "id": "cap-orphan", "title": "Orphan", "kind": "capability", "parent": null,
            "summary": "dangling relation", "files": ["src/lib.rs", REGISTRY],
            "relations": [{"kind": "depends_on", "target": "cap-missing"}],
            "provenance": {"objectives": [], "tasks": [], "agents": [], "commits": [], "tests": [], "deploys": [], "artifacts": [], "discussions": []}
        }]
    })
    .to_string();
    let base = repo.commit(
        &[("src/lib.rs", "pub fn a() {}\n"), (REGISTRY, &bad_reg)],
        "main",
    );
    let id = store
        .mission_add("demo", &json!([repo.bare]), "human")
        .unwrap();
    sync(&store, &repo, &mission(&store, id), &Value::Null, false);
    let snapped = row(&store, id);
    assert_eq!(snapped["counts"]["unassociated_wild"], 0);
    assert_eq!(snapped["counts"]["stale_references"], 0);
    assert!(snapped["counts"]["invalid_relations"].as_u64().unwrap() > 0);
    assert!(
        snapped["sync_task"].is_i64(),
        "dirty invalid_relations must dispatch sync: {snapped}"
    );

    // Landing a branch whose registry still has invalid relations is refused.
    let bad_reg_v2 = bad_reg.replace("dangling relation", "still dangling relation");
    repo.commit(&[(REGISTRY, &bad_reg_v2)], "spawn/bad");
    repo.reset(&base);
    let (m, r) = pending(&store, id, "bad", Value::Null, &base, &base);
    sync(&store, &repo, &m, &r, false);
    assert_eq!(
        repo.main(),
        base,
        "must not land registry with invalid relations"
    );
}

#[test]
fn feature_map_sync_stuck_auto_clears_when_main_becomes_clean() {
    let schema = TestSchema::new("feature_sync_alert_clear");
    let store = schema.store();
    let repo = Repo::new("alert-clear");
    let first = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let id = store
        .mission_add("demo", &json!([repo.bare]), "human")
        .unwrap();
    let other = store
        .mission_add("other", &json!([repo.bare]), "human")
        .unwrap();
    let other_key = format!("feature_map_sync:{other}:{first}");
    store
        .alert_record(&json!({
            "type": "alert.fired",
            "kind": "feature_map_sync_stuck",
            "key": other_key,
            "subject": format!("mission #{other}"),
            "text": "other mission stuck",
        }))
        .unwrap();

    // Trigger feature_map_sync_stuck for `id` on a new dirty head after 3 attempts.
    let _second = repo.commit(&[("src/b.rs", "pub fn b() {}\n")], "main");
    let m = mission(&store, id);
    let stuck = json!({"head_commit": first, "sync_commit": first, "sync_attempts": 3});
    sync(&store, &repo, &m, &stuck, false);
    let key = format!("feature_map_sync:{id}:{first}");
    let rows = store.alert_rows_of(&["feature_map_sync_stuck"]).unwrap();
    assert!(rows.iter().any(|r| r["key"] == key && r["state"] == "open"));

    // Advance main to a clean registry -> `id`'s stuck alert clears, `other`'s stays open.
    let clean = repo.commit(
        &[(REGISTRY, &registry(&["src/lib.rs", "src/b.rs", REGISTRY]))],
        "main",
    );
    sync(&store, &repo, &m, &row(&store, id), false);
    let rows = store.alert_rows_of(&["feature_map_sync_stuck"]).unwrap();
    let mine = rows.iter().find(|r| r["key"] == key).expect("my alert");
    assert_eq!(mine["state"], "cleared");
    assert_eq!(
        mine["cleared_evidence"],
        json!({"head": clean, "reason": "registry clean"})
    );
    let theirs = rows
        .iter()
        .find(|r| r["key"] == other_key)
        .expect("other alert");
    assert_eq!(theirs["state"], "open");

    // Pre-existing stuck alert on an already-clean steady head also auto-clears on next tick.
    let legacy_key = format!("feature_map_sync:{id}:legacy123");
    store
        .alert_record(&json!({
            "type": "alert.fired",
            "kind": "feature_map_sync_stuck",
            "key": legacy_key,
            "subject": format!("mission #{id}"),
            "text": "legacy stuck alert",
        }))
        .unwrap();
    sync(&store, &repo, &m, &row(&store, id), false);
    let rows = store.alert_rows_of(&["feature_map_sync_stuck"]).unwrap();
    let legacy = rows
        .iter()
        .find(|r| r["key"] == legacy_key)
        .expect("legacy alert");
    assert_eq!(legacy["state"], "cleared");
    assert_eq!(
        legacy["cleared_evidence"],
        json!({"head": clean, "reason": "registry clean"})
    );
}
