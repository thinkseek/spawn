//! The feature sync against a real store and real bare sources: one sync
//! task per head, the loop guards (I1–I6), and the fail-closed landing of
//! an ungated review mission's registry change, never a gated one's.

use std::path::PathBuf;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::{REGISTRY, sync_mission};
use crate::sources::test_git;

/// A bare source and a work tree that pushes to it.
struct Repo {
    dir: PathBuf,
    work: String,
    bare: String,
}

impl Repo {
    fn new(case: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("spawn-feature-sync-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work").display().to_string();
        let bare = dir.join("source.git").display().to_string();
        test_git(&["init", "-q", "-b", "main", &work]).expect("a work tree");
        test_git(&["init", "-q", "--bare", "-b", "main", &bare]).expect("a bare source");
        Self { dir, work, bare }
    }

    /// Commit `files` on the work tree and push it to `refs/heads/<to>`.
    fn commit(&self, files: &[(&str, &str)], to: &str) -> String {
        for (path, text) in files {
            let path = PathBuf::from(&self.work).join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        test_git(&["-C", &self.work, "add", "-A"]).unwrap();
        test_git(&["-C", &self.work, "commit", "-q", "-m", "change"]).unwrap();
        let target = format!("HEAD:refs/heads/{to}");
        test_git(&["-C", &self.work, "push", "-q", &self.bare, &target]).unwrap();
        test_git(&["-C", &self.work, "rev-parse", "HEAD"]).unwrap()
    }

    fn main(&self) -> String {
        test_git(&["--git-dir", &self.bare, "rev-parse", "refs/heads/main"]).unwrap()
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A registry whose one domain owns `files`.
fn registry(files: &[&str]) -> String {
    json!({"schema_version": 1, "initiative_id": "demo",
           "boundary": {"project_name": "demo", "description": "all", "included_categories": [],
                        "exclusions": []},
           "features": [{"id": "domain-core", "title": "Core", "kind": "domain", "parent": null,
                         "summary": "the core", "files": files, "relations": [],
                         "provenance": {"objectives": [], "tasks": [], "agents": [],
                                        "commits": [], "tests": [], "deploys": [],
                                        "artifacts": [], "discussions": []}}]})
    .to_string()
}

fn mission(store: &PostgresStore, id: i64) -> Value {
    let missions = store.feature_missions().unwrap();
    let mut rows = missions.as_array().unwrap().iter();
    rows.find(|m| m["id"] == id).cloned().expect("the mission")
}

fn row(store: &PostgresStore, id: i64) -> Value {
    store.feature_map_rows().unwrap()[id.to_string()].clone()
}

fn tasks(store: &PostgresStore, id: i64) -> usize {
    mission(store, id)["tasks"].as_array().unwrap().len()
}

fn sync(store: &PostgresStore, repo: &Repo, mission: &Value, row: &Value, blocked: bool) {
    sync_mission(store, mission, &repo.bare, row, blocked).expect("synced");
}

/// A code repository with no registry yet gets one sync task for its head,
/// none again at that head (steady, I1) or beside it in flight (I2); the
/// stuck cap alerts instead (I4), and a clean registry resets it (I3).
#[test]
fn a_new_code_repo_gets_one_sync_task_per_head_and_the_guards_hold() {
    let schema = TestSchema::new("feature_sync_dispatch");
    let store = schema.store();
    let repo = Repo::new("dispatch");
    let first = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let id = store
        .mission_add("demo", &json!([repo.bare]), "human")
        .unwrap();
    sync(&store, &repo, &mission(&store, id), &Value::Null, false);
    let synced = row(&store, id);
    assert_eq!(synced["head_commit"], first, "{synced}");
    assert_eq!(synced["registry"], Value::Null);
    assert_eq!(synced["counts"]["in_scope"], 1, "the new repo is in scope");
    assert_eq!(synced["counts"]["unassociated_wild"], 1);
    assert_eq!(synced["sync_commit"], first);
    assert_eq!(synced["sync_attempts"], 1);
    let task = synced["sync_task"].as_i64().expect("a sync task");
    let assigned = mission(&store, id);
    assert_eq!(assigned["tasks"][0]["id"], task);
    assert_eq!(assigned["tasks"][0]["kind"], "ephemeral");
    assert!(
        assigned["tasks"][0]["brief"]
            .as_str()
            .unwrap()
            .contains(REGISTRY)
    );

    // Steady: the same head reads nothing again.
    sync(&store, &repo, &assigned, &synced, false);
    assert_eq!(tasks(&store, id), 1);
    // I2: main moves while the task is in flight: snapshot only.
    let second = repo.commit(&[("src/b.rs", "pub fn b() {}\n")], "main");
    sync(&store, &repo, &assigned, &synced, false);
    assert_eq!(tasks(&store, id), 1);
    assert_eq!(row(&store, id)["head_commit"], second);
    assert_eq!(row(&store, id)["counts"]["unassociated_wild"], 2);
    // I1: a head a task was dispatched for is not dispatched again.
    let at_head = json!({"head_commit": first, "sync_commit": second, "sync_attempts": 1});
    sync(&store, &repo, &assigned, &at_head, false);
    assert_eq!(tasks(&store, id), 1);
    // I4: past the cap, an alert and no task.
    let stuck = json!({"head_commit": first, "sync_commit": first, "sync_attempts": 3});
    sync(&store, &repo, &assigned, &stuck, false);
    sync(&store, &repo, &assigned, &stuck, false);
    assert_eq!(tasks(&store, id), 1);
    let mut client = postgres::Client::connect(schema.url(), postgres::NoTls).unwrap();
    client
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .unwrap();
    let alerts: i64 = client
        .query_one(
            "select count(*) from spawn_alerts where kind = 'feature_map_sync_stuck'",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(alerts, 1, "one alert per stuck run");
    // I3: a clean registry resets the attempts and dispatches nothing.
    store
        .feature_map_sync_mark(id, Some(&second), None, 3)
        .unwrap();
    let files = ["src/lib.rs", "src/b.rs", REGISTRY];
    let clean = repo.commit(&[(REGISTRY, &registry(&files))], "main");
    sync(&store, &repo, &assigned, &row(&store, id), false);
    let reset = row(&store, id);
    assert_eq!(reset["head_commit"], clean);
    assert_eq!(reset["sync_attempts"], 0, "{reset}");
    assert_eq!(reset["counts"]["unassociated_wild"], 0);
    assert!(reset["registry"].as_str().unwrap().contains("domain-core"));
    assert_eq!(tasks(&store, id), 1);
}

/// Nothing in scope (I5) and a halted or paused mission (I6) dispatch
/// nothing, though the snapshot is still read.
#[test]
fn nothing_in_scope_or_a_blocked_mission_dispatches_nothing() {
    let schema = TestSchema::new("feature_sync_guards");
    let store = schema.store();
    let empty = Repo::new("empty");
    let head = empty.commit(&[("target/out.bin", "built")], "main");
    let id = store
        .mission_add("empty", &json!([empty.bare]), "human")
        .unwrap();
    sync(&store, &empty, &mission(&store, id), &Value::Null, false);
    assert_eq!(row(&store, id)["head_commit"], head);
    assert_eq!(row(&store, id)["counts"]["in_scope"], 0);
    assert_eq!(tasks(&store, id), 0);

    let code = Repo::new("blocked");
    code.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let id = store
        .mission_add("blocked", &json!([code.bare]), "human")
        .unwrap();
    sync(&store, &code, &mission(&store, id), &Value::Null, true);
    assert_eq!(row(&store, id)["counts"]["unassociated_wild"], 1);
    assert_eq!(row(&store, id)["sync_task"], Value::Null);
    assert_eq!(tasks(&store, id), 0);
}

/// An accepted sync task of a mission without a gate lands only when its
/// branch changes the registry alone and the registry parses; a gated
/// mission's never lands here and stays pending for its gate.
#[test]
fn only_an_ungated_review_task_changing_the_registry_alone_lands() {
    let schema = TestSchema::new("feature_sync_land");
    let store = schema.store();
    let repo = Repo::new("land");
    let base = repo.commit(&[("src/lib.rs", "pub fn a() {}\n")], "main");
    let id = store
        .mission_add("review", &json!([repo.bare]), "human")
        .unwrap();
    let pending = |agent: &str, gate: Value| {
        let mut m = mission(&store, id);
        m["gate"] = gate;
        m["tasks"] = json!([{"id": 7, "state": "accepted", "agent_id": agent}]);
        m
    };
    let arm = |store: &PostgresStore| {
        store
            .feature_map_upsert(id, &base, REGISTRY, None, &json!({}), false)
            .unwrap();
        store
            .feature_map_sync_mark(id, Some(&base), Some(7), 1)
            .unwrap();
    };
    let good = registry(&["src/lib.rs", REGISTRY]);

    // A branch that also touches code: refused, main unmoved, task cleared.
    repo.commit(
        &[(REGISTRY, &good), ("src/lib.rs", "pub fn x() {}\n")],
        "spawn/wide",
    );
    arm(&store);
    sync(
        &store,
        &repo,
        &pending("wide", Value::Null),
        &row(&store, id),
        false,
    );
    assert_eq!(repo.main(), base);
    assert_eq!(row(&store, id)["sync_task"], Value::Null);

    // An unparsable registry alone: refused.
    test_git(&["-C", &repo.work, "reset", "-q", "--hard", &base]).unwrap();
    repo.commit(&[(REGISTRY, "{not json")], "spawn/broken");
    arm(&store);
    sync(
        &store,
        &repo,
        &pending("broken", Value::Null),
        &row(&store, id),
        false,
    );
    assert_eq!(repo.main(), base);

    // A gated mission's accepted task waits for its gate: nothing lands.
    test_git(&["-C", &repo.work, "reset", "-q", "--hard", &base]).unwrap();
    let branch = repo.commit(&[(REGISTRY, &good)], "spawn/narrow");
    arm(&store);
    sync(
        &store,
        &repo,
        &pending("narrow", json!("/g")),
        &row(&store, id),
        false,
    );
    assert_eq!(repo.main(), base);
    assert_eq!(row(&store, id)["sync_task"], 7, "still pending its gate");

    // The registry alone, without a gate: one merge on main.
    sync(
        &store,
        &repo,
        &pending("narrow", Value::Null),
        &row(&store, id),
        false,
    );
    let landed = repo.main();
    assert_ne!(landed, base);
    let parents = test_git(&["--git-dir", &repo.bare, "rev-parse", &format!("{landed}^@")]);
    assert_eq!(parents.unwrap(), format!("{base}\n{branch}"));
    let after = row(&store, id);
    assert_eq!(after["head_commit"], landed);
    assert_eq!(after["sync_task"], Value::Null);
    assert_eq!(after["counts"]["unassociated_wild"], 0, "{after}");
    assert_eq!(after["sync_attempts"], 0);
}
