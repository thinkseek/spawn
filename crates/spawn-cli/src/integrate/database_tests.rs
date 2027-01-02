#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use postgres::GenericClient;

use super::Integrator;
use crate::sources::test_git as git;

struct Db {
    store: Arc<PostgresStore>,
    // One owner connection reused by every raw-SQL assertion and fixture
    // write in this test: opening and authenticating a fresh connection per
    // event cost ~9 ms each, and callers that insert hundreds of events pay
    // that hundreds of times. The schema `SET` is session-scoped, so it
    // applies to the cached connection for the test's lifetime. Declared
    // before `_schema` so the idle client drops before `TestSchema::drop`.
    admin: std::sync::Mutex<postgres::Client>,
    // Kept for its `Drop` cleanup (drops the test schema); the cached admin
    // connection above already has that schema in its search_path.
    _schema: spawn_postgres::testing::TestSchema,
}

impl Db {
    fn new(case: &str) -> Self {
        let schema = spawn_postgres::testing::TestSchema::new(case);
        let url = schema.url().to_string();
        let store = schema.store();
        let mut admin = postgres::Client::connect(&url, postgres::NoTls).expect("admin connection");
        admin
            .batch_execute(&format!("set search_path to {}", schema.name()))
            .expect("schema");
        Self {
            store: Arc::new(store),
            admin: std::sync::Mutex::new(admin),
            _schema: schema,
        }
    }

    fn admin(&self) -> std::sync::MutexGuard<'_, postgres::Client> {
        self.admin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn gated_mission(&self, source: &str, scenarios: &Path) -> i64 {
        let mission = self
            .store
            .mission_add("gated", &json!([source]), "human")
            .expect("add");
        self.store
            .mission_configure(
                mission,
                Some(&scenarios.to_string_lossy()),
                "gate",
                None,
                None,
                &[],
            )
            .expect("configure");
        mission
    }

    fn reported_task(&self, mission: i64, worker: &str) -> i64 {
        let task = self
            .store
            .task_assign(mission, "ephemeral", worker, "brief", "default")
            .expect("assign");
        self.store.task_delivered(task, 1).expect("delivered");
        assert!(self.store.task_reported(task, "done").expect("reported"));
        task
    }

    fn record(&self, record: &Value) {
        self.store.integrator_record(record).expect("record");
    }

    fn mission(&self, id: i64) -> Value {
        self.store.mission_board(50).expect("board")["missions"]
            .as_array()
            .expect("missions")
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
            .expect("the mission")
    }

    fn task_field(&self, mission: i64, task: i64, field: &str) -> String {
        self.mission(mission)["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .find(|r| r["id"] == task)
            .and_then(|r| r[field].as_str())
            .expect(field)
            .to_string()
    }

    fn gated(&self, mission: i64) -> super::Mission {
        serde_json::from_value::<Vec<super::Mission>>(self.store.gated_missions().expect("gated"))
            .expect("missions")
            .into_iter()
            .find(|m| m.id == mission)
            .expect("the mission")
    }

    fn ready_task(&self, task: i64) -> super::Task {
        serde_json::from_value::<Vec<super::Mission>>(self.store.gated_missions().expect("gated"))
            .expect("missions")
            .into_iter()
            .flat_map(|m| m.tasks)
            .find(|r| r.id == task)
            .expect("the task")
    }

    fn control_records(&self, kind: &str) -> Vec<Value> {
        self.admin()
            .query(
                "select kind -> 'detail' -> 'record' from spawn_events
                 where session_id = 'session_control'
                   and kind -> 'detail' -> 'record' ->> 'type' = $1
                 order by session_seq",
                &[&kind],
            )
            .expect("records")
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    fn verdicts(&self, task: i64) -> Vec<String> {
        self.control_records("task.gated")
            .into_iter()
            .filter(|r| r["id"] == task)
            .filter_map(|r| r["verdict"].as_str().map(str::to_string))
            .collect()
    }

    fn last_verdict(&self) -> Value {
        self.control_records("task.gated")
            .pop()
            .expect("the verdict")
    }
}

fn scratch_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn room_to_spare() -> crate::gate::Room {
    crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    )
}

fn test_gate_env() -> Vec<(String, String)> {
    std::env::var("PATH")
        .map(|p| vec![("PATH".to_string(), p)])
        .unwrap_or_default()
}

fn world(tag: &str, gate: &str) -> (PathBuf, String, PathBuf, Integrator) {
    let base = scratch_dir(&format!("spawn-db-{tag}"));
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_s = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_s]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    super::tests::commit_in(&seed_s, "base");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_s, &source]).expect("bare source");
    let scenarios = base.join("scenarios");
    std::fs::create_dir_all(&scenarios).expect("scenarios");
    let gate_path = base.join("gate.sh");
    std::fs::write(&gate_path, gate).expect("gate");
    let integrator = Integrator::new(
        base.join("host"),
        gate_path,
        test_gate_env(),
        room_to_spare(),
        super::DEFAULT_GATES,
    );
    (base, source, scenarios, integrator)
}

fn source_main(source: &str) -> String {
    git(&["--git-dir", source, "rev-parse", "refs/heads/main"]).expect("main")
}

fn push_work(base: &Path, source: &str, agent: &str, file: &str) -> String {
    let clone = base.join(format!("agent-{file}"));
    let clone_s = clone.to_string_lossy().to_string();
    git(&["clone", "-q", source, &clone_s]).expect("clone");
    std::fs::write(clone.join(file), "work\n").expect("write");
    super::tests::commit_in(&clone_s, "work");
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        "origin",
        &format!("HEAD:refs/heads/spawn/{agent}"),
    ])
    .expect("push branch");
    git(&["-C", &clone_s, "rev-parse", "HEAD"]).expect("work")
}

fn gate_holding_then(marks: &Path, lines: &str, verdict: &str, exit: i32) -> String {
    let m = marks.to_string_lossy();
    format!(
        "echo \"$3\" >>'{m}/started'\n\
         while [ ! -e '{m}/release' ]; do sleep 0.05; done\n\
         {lines}printf '%s\\n' '{verdict}' >\"$SPAWN_GATE_VERDICT\"\nexit {exit}\n"
    )
}

fn holding_gate(marks: &Path) -> String {
    gate_holding_then(marks, "", r#"{"verdict":"accepted"}"#, 0)
}

struct Release(PathBuf);
impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

struct StopUnits(PathBuf);
impl Drop for StopUnits {
    fn drop(&mut self) {
        let judgings = self.0.join(super::judging::DIRECTORY);
        for j in std::fs::read_dir(&judgings).into_iter().flatten().flatten() {
            for p in std::fs::read_dir(j.path()).into_iter().flatten().flatten() {
                let name = p.file_name().to_string_lossy().to_string();
                if name.starts_with("spawn-gate-") {
                    let _ = std::process::Command::new("systemctl")
                        .args(["--user", "stop", "--", &format!("{name}.service")])
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
    }
}

fn started(marks: &Path) -> Vec<String> {
    std::fs::read_to_string(marks.join("started"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn wait_started(marks: &Path, count: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let s = started(marks);
        if s.len() >= count || std::time::Instant::now() > deadline {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn cleanup_paths(paths: &[&Path]) {
    for p in paths {
        let _ = std::fs::remove_dir_all(p);
    }
}

fn pass_settle(integrator: &Integrator, store: &Arc<PostgresStore>) -> Result<(), String> {
    integrator.pass_on(store)?;
    integrator.settle();
    Ok(())
}

fn mirror_of(integrator: &Integrator, source: &str) -> String {
    crate::sources::ensure_mirror(&integrator.judge.root, Some(source))
        .expect("mirror")
        .to_string_lossy()
        .to_string()
}

fn parent(repos: &[&str], commit: &str, n: u8) -> String {
    repos
        .iter()
        .find_map(|r| git(&["--git-dir", r, "rev-parse", &format!("{commit}^{n}")]).ok())
        .unwrap_or_else(|| panic!("no parent {n} of {commit} in {repos:?}"))
}

fn reported_w(db: &Db, source: &str, scenarios: &Path) -> (i64, i64, String) {
    let mission = db.gated_mission(source, scenarios);
    let task = db.reported_task(mission, "w");
    let agent = db.task_field(mission, task, "agent_id");
    (mission, task, agent)
}

#[test]
fn gates_run_per_mission_concurrently() {
    let marks = scratch_dir("spawn-db-gate-marks");
    let _release = Release(marks.clone());
    let (base_a, source_a, scenarios, mut integrator) =
        world("concurrent-a", &holding_gate(&marks));
    integrator.gates = 3;
    let (base_b, source_b, _, _) = world("concurrent-b", "exit 1\n");
    let db = Db::new("concurrent_gates");
    let (a, b, d) = (
        db.gated_mission(&source_a, &scenarios),
        db.gated_mission(&source_b, &scenarios),
        db.gated_mission(&source_a, &scenarios),
    );
    let (a1, a2, b1, d1) = (
        db.reported_task(a, "a1"),
        db.reported_task(a, "a2"),
        db.reported_task(b, "b1"),
        db.reported_task(d, "d1"),
    );
    let p_a1 = push_work(
        &base_a,
        &source_a,
        &db.task_field(a, a1, "agent_id"),
        "a1.txt",
    );
    let p_a2 = push_work(
        &base_a,
        &source_a,
        &db.task_field(a, a2, "agent_id"),
        "a2.txt",
    );
    let p_b = push_work(
        &base_b,
        &source_b,
        &db.task_field(b, b1, "agent_id"),
        "b1.txt",
    );
    let p_d = push_work(
        &base_a,
        &source_a,
        &db.task_field(d, d1, "agent_id"),
        "d1.txt",
    );
    let hold = |count: usize| {
        for _ in 0..3 {
            integrator.pass_on(&db.store).expect("pass while gates run");
        }
        std::thread::sleep(Duration::from_millis(500));
        let now = started(&marks);
        assert_eq!(now.len(), count, "{now:?}");
    };
    let release = || {
        std::fs::write(marks.join("release"), "").expect("release");
        integrator.settle();
        std::fs::remove_file(marks.join("release")).expect("hold again");
    };
    integrator.pass_on(&db.store).expect("first pass");
    let (ma, mb) = (
        mirror_of(&integrator, &source_a),
        mirror_of(&integrator, &source_b),
    );
    let repos = [ma.as_str(), mb.as_str()];
    let mut first: Vec<String> = wait_started(&marks, 2)
        .iter()
        .map(|c| parent(&repos, c, 2))
        .collect();
    first.sort();
    let mut expected = vec![p_a1.clone(), p_b.clone()];
    expected.sort();
    assert_eq!(first, expected);
    hold(2);
    assert_eq!(db.mission(d)["tasks"][0]["state"], "reported");
    release();
    assert_eq!(parent(&[&source_b], &source_main(&source_b), 2), p_b);
    let a1_main = source_main(&source_a);
    assert_eq!(parent(&[&source_a], &a1_main, 2), p_a1);
    integrator.pass_on(&db.store).expect("next pass");
    let second = wait_started(&marks, 3);
    assert_eq!(parent(&repos, &second[2], 2), p_d);
    assert_eq!(parent(&repos, &second[2], 1), a1_main);
    hold(3);
    release();
    assert_eq!(db.mission(d)["tasks"][0]["state"], "landed");
    let d_main = source_main(&source_a);
    integrator.pass_on(&db.store).expect("pass after");
    let third = wait_started(&marks, 4);
    assert_eq!(parent(&repos, &third[3], 2), p_a2);
    assert_eq!(parent(&repos, &third[3], 1), d_main);
    std::fs::write(marks.join("release"), "").expect("release");
    integrator.settle();
    assert!(
        db.mission(a)["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["state"] == "landed")
    );
    cleanup_paths(&[&base_a, &base_b, &marks]);
}

#[test]
fn a_cap_of_one_gates_one_mission_at_a_time() {
    let marks = scratch_dir("spawn-db-gate-cap");
    let _release = Release(marks.clone());
    let (base_a, source_a, scenarios, mut integrator) = world("cap-one-a", &holding_gate(&marks));
    integrator.gates = 1;
    let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
    integrator
        .judge
        .gate_env
        .push(("SPAWN_TEST_DATABASE_URL".to_string(), url));
    let (base_b, source_b, _, _) = world("cap-one-b", "exit 1\n");
    let db = Db::new("cap_one");
    let (a, b) = (
        db.gated_mission(&source_a, &scenarios),
        db.gated_mission(&source_b, &scenarios),
    );
    let (a1, b1) = (db.reported_task(a, "a1"), db.reported_task(b, "b1"));
    let p_a1 = push_work(
        &base_a,
        &source_a,
        &db.task_field(a, a1, "agent_id"),
        "a1.txt",
    );
    let p_b = push_work(
        &base_b,
        &source_b,
        &db.task_field(b, b1, "agent_id"),
        "b1.txt",
    );
    integrator.pass_on(&db.store).expect("a pass");
    let (ma, mb) = (
        mirror_of(&integrator, &source_a),
        mirror_of(&integrator, &source_b),
    );
    let repos = [ma.as_str(), mb.as_str()];
    let heads = || -> Vec<String> {
        started(&marks)
            .iter()
            .map(|c| parent(&repos, c, 2))
            .collect()
    };
    integrator.pass_on(&db.store).expect("another pass");
    wait_started(&marks, 1);
    assert_eq!(heads(), vec![p_a1.clone()]);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(heads(), vec![p_a1]);
    std::fs::write(marks.join("release"), "").expect("release");
    integrator.settle();
    pass_settle(&integrator, &db.store).expect("pass after");
    assert_eq!(heads().last(), Some(&p_b));
    assert_eq!(db.mission(b)["tasks"][0]["state"], "landed");
    cleanup_paths(&[&base_a, &base_b, &marks]);
}

const INSERT_EVENT_SQL: &str = "insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
             values ($1, $2, 'test', jsonb_build_object('name', $3::text, 'detail', $4::jsonb),
                     (select coalesce(max(session_seq), 0) + 1 from spawn_events where session_id = $2), $5)";

fn insert_event<C: GenericClient>(
    client: &mut C,
    task: &super::Task,
    at: i64,
    name: &str,
    detail: &Value,
) {
    client
        .execute(
            INSERT_EVENT_SQL,
            &[&task.agent_id, &task.session_id, &name, detail, &at],
        )
        .expect("write event");
}

fn session_event(db: &Db, task: &super::Task, at: i64, name: &str, detail: &Value) {
    let mut client = db.admin();
    insert_event(&mut *client, task, at, name, detail);
}

fn tool_work(db: &Db, task: &super::Task, from: i64, to: i64) {
    // Hundreds of events share one transaction and one connection: each
    // autocommit INSERT otherwise forces its own WAL flush (~13 ms). The
    // budget pass only reads the events after this helper returns, so the
    // atomic batch is observationally identical.
    let mut client = db.admin();
    let mut transaction = client.transaction().expect("begin tool events");
    for (call, at) in (from..to).step_by(30_000).enumerate() {
        let id = json!({"tool_use_id": format!("toolu_{}_{call}", task.id)});
        insert_event(&mut transaction, task, at, "tool.started", &id);
        insert_event(&mut transaction, task, at + 10_000, "tool.completed", &id);
        insert_event(
            &mut transaction,
            task,
            at + 20_000,
            "screen.observed",
            &json!({}),
        );
    }
    transaction.commit().expect("commit tool events");
}

#[test]
fn the_budget_pass_aborts_an_overrun_and_not_a_stop() {
    let db = Db::new("budget_pass");
    let mission = db
        .store
        .mission_add("budget", &json!(["/nowhere.git"]), "human")
        .expect("add");
    db.store
        .mission_configure(
            mission,
            Some("/nowhere/scenarios"),
            "gate",
            Some(&json!({"minutes": 60})),
            None,
            &[],
        )
        .expect("configure");
    let now = super::now_ms();
    let min = 60_000;
    let deliver_at = |worker: &str, delivered: i64| {
        let id = db
            .store
            .task_assign(mission, "ephemeral", worker, "brief", "default")
            .expect("assign");
        db.store.task_delivered(id, 1).expect("delivered");
        db.admin()
            .execute(
                "update mission_tasks set delivered_at_ms = $2 where id = $1",
                &[&id, &delivered],
            )
            .expect("set delivered");
        id
    };
    let stopped_at = now - 5 * 60 * min - 13 * min;
    let stopped = deliver_at("worker_stopped", stopped_at);
    let task = db.ready_task(stopped);
    tool_work(&db, &task, stopped_at + 5_000, stopped_at + 13 * min);
    session_event(
        &db,
        &task,
        stopped_at + 13 * min,
        "tool.started",
        &json!({"tool_use_id": "toolu_open"}),
    );
    session_event(&db, &task, now - min, "command.accepted", &json!({}));
    assert_eq!(
        Integrator::enforce_budget(&db.store, &db.gated(mission)).expect("pass"),
        Vec::<i64>::new()
    );
    assert_eq!(db.task_field(mission, stopped, "state"), "delivered");

    let overran_at = now - 70 * min;
    let overran = deliver_at("worker_overran", overran_at);
    tool_work(&db, &db.ready_task(overran), overran_at + 5_000, now);
    assert_eq!(
        Integrator::enforce_budget(&db.store, &db.gated(mission)).expect("pass"),
        vec![overran]
    );
    assert_eq!(db.task_field(mission, stopped, "state"), "delivered");
    assert_eq!(db.task_field(mission, overran, "state"), "cancelled");
    let stops: i64 = db
        .admin()
        .query_one(
            "select count(*) from spawn_commands where idempotency_key = $1",
            &[&format!("integrate-abort-{overran}")],
        )
        .unwrap()
        .get(0);
    assert_eq!(stops, 1);
}

fn setup_objective_mission(db: &Db, base: &Path, ids: &[u32]) -> i64 {
    let (backlog, scenarios) = (base.join("backlog"), base.join("scenarios"));
    for d in [&backlog, &scenarios] {
        std::fs::create_dir_all(d).unwrap();
    }
    for &id in ids {
        std::fs::write(
            backlog.join(format!("{id:03}.json")),
            json!({"id": id, "title": format!("Objective {id}"), "prompt": "Do it."}).to_string(),
        )
        .unwrap();
    }
    db.store
        .resident_propose("rh", "Pursues objectives")
        .unwrap();
    db.store.resident_approve("rh").unwrap();
    let src = base.join("source.git").to_string_lossy().to_string();
    let mission = db.store.mission_add("rh", &json!([src]), "human").unwrap();
    let cfg = json!({"backlog": backlog.to_string_lossy(), "resident": "rh", "workers": 1});
    db.store
        .mission_configure(
            mission,
            Some(&scenarios.to_string_lossy()),
            "gate",
            None,
            Some(&cfg),
            &[],
        )
        .unwrap();
    mission
}

#[test]
fn three_rejections_of_one_objective_yield_it_and_halt_nothing() {
    let base = scratch_dir("spawn-db-halt-obj");
    let db = Db::new("halt_per_objective");
    let mission = setup_objective_mission(&db, &base, &[19, 21]);
    let none = std::collections::BTreeSet::new();
    let pass =
        || crate::objectives::assign_next(&db.store, None, &db.gated(mission), &none).unwrap();
    let rej_run = || {
        let r = db.gated(mission);
        (r.gate_rejections, r.gate_rejection_objective)
    };
    let obj_task = |obj: u32| {
        db.gated(mission)
            .tasks
            .into_iter()
            .find(|t| t.objective == Some(obj))
            .unwrap()
            .id
    };
    let reject_n = |task: i64, from: i32, count: i32| {
        for rev in from..from + count {
            db.store.task_delivered(task, 1).unwrap();
            assert!(
                db.store
                    .task_reported(task, "## Outcome\nhalf of it")
                    .unwrap()
            );
            db.record(&json!({
                "type": "task.gated", "id": task, "revision": rev,
                "verdict": "rejected", "base": "b", "note": "a check failed",
            }));
        }
    };
    pass();
    let t19 = obj_task(19);
    reject_n(t19, 0, 2);
    assert_eq!(rej_run(), (2, Some(19)));
    reject_n(t19, 2, 1);
    assert_eq!(rej_run(), (3, Some(19)));
    assert_eq!(super::halt_reason(&db.gated(mission), 0), None);
    assert_eq!(pass().len(), 1);
    assert_eq!(db.task_field(mission, t19, "state"), "cancelled");
    let cancels = db.control_records("task.cancelled");
    assert_eq!(cancels.len(), 1);
    let expected_reason = format!(
        "3 gate rejections in a row, all objective 19's tasks: task #{t19} yields its slot \
         to the next objective instead of halting the mission, its work set aside"
    );
    assert_eq!(
        (
            cancels[0]["id"].as_i64(),
            cancels[0]["by"].as_str(),
            &cancels[0]["rejections"],
            &cancels[0]["yielded"],
            cancels[0]["reason"].as_str(),
        ),
        (
            Some(t19),
            Some("spawn-integrate"),
            &json!(3),
            &json!(true),
            Some(expected_reason.as_str()),
        )
    );
    let stops: i64 = db
        .admin()
        .query_one(
            "select count(*) from spawn_commands where idempotency_key = $1",
            &[&format!("integrate-yield-{t19}")],
        )
        .unwrap()
        .get(0);
    assert_eq!(
        (stops, rej_run(), &db.mission(mission)["halted"]),
        (1, (0, None), &Value::Null)
    );
    let t21 = obj_task(21);
    reject_n(t21, 0, 1);
    assert_eq!(rej_run(), (1, Some(21)));
    db.store.task_delivered(t21, 2).unwrap();
    assert!(db.store.task_reported(t21, "again").unwrap());
    db.record(&json!({"type": "task.gated", "id": t21, "revision": 1, "verdict": "stale", "reason": "behind"}));
    assert_eq!(rej_run(), (1, Some(21)));
    db.record(&json!({"type": "task.gated", "id": t21, "revision": 1, "verdict": "rejected", "base": "b", "note": "a check failed"}));
    assert_eq!(
        (rej_run(), super::halt_reason(&db.gated(mission), 0)),
        ((2, Some(21)), None)
    );
    cleanup_paths(&[&base]);
}

fn judge_aborted(
    db: &Db,
    task: i64,
    main: &str,
    mission: i64,
    silent: &super::SilentRepeatTracker,
    judging: impl FnOnce() -> Result<bool, String>,
) {
    let row = db.ready_task(task);
    super::judged_or_aborted(
        &super::OutcomeEnv {
            store: &db.store,
            task: &row,
            main,
            mission,
            silent,
            backoff_base: Duration::from_mins(5),
            host_cap: super::HOST_FAULT_CAP,
            scenarios: 0,
            scenario_names: &[],
        },
        judging,
    );
}

#[test]
fn a_judging_that_panics_before_its_verdict_is_recorded_aborted() {
    let (base, source, scenarios, integrator) = world("judging-fails", "exit 1\n");
    let db = Db::new("judging_fails");
    let main = source_main(&source);
    let mission = db.gated_mission(&source, &scenarios);
    let task = db.reported_task(mission, "w");
    let silent = super::SilentRepeatTracker::new();
    judge_aborted(&db, task, &main, mission, &silent, || {
        Err("fetch the pushed branch: no such repository".to_string())
    });
    assert!(db.verdicts(task).is_empty());
    judge_aborted(&db, task, &main, mission, &silent, || {
        panic!("a bug in the judging")
    });
    judge_aborted(&db, task, &main, mission, &silent, || {
        panic!("another bug, {}", "formatted")
    });
    assert_eq!(db.verdicts(task), vec!["aborted", "aborted"]);
    let reasons: Vec<String> = db
        .control_records("task.gated")
        .into_iter()
        .filter(|r| r["verdict"] == "aborted")
        .filter_map(|r| r["reason"].as_str().map(str::to_string))
        .collect();
    assert!(reasons[0].contains("a bug in the judging"), "{reasons:?}");
    assert!(reasons[1].contains("another bug, formatted"), "{reasons:?}");
    judge_aborted(&db, task, &main, mission, &silent, || {
        db.record(&json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "stale", "reason": "behind"}));
        db.record(&json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "rejected", "base": main, "note": "no"}));
        Err("then the landing failed".to_string())
    });
    assert_eq!(
        db.verdicts(task),
        vec!["aborted", "aborted", "stale", "rejected"]
    );
    let other = db.reported_task(mission, "x");
    for _ in 0..3 {
        judge_aborted(&db, other, &main, mission, &silent, || panic!("again"));
    }
    assert_eq!(db.verdicts(other), vec!["aborted"; 3]);
    integrator.pass_on(&db.store).expect("a pass");
    assert!(
        db.mission(mission)["halted"]
            .as_str()
            .is_some_and(|t| t.contains("gate aborts in a row"))
    );
    cleanup_paths(&[&base]);
}

#[test]
fn evidence_gap_error_is_not_silently_bounded_into_a_host_fault_loop() {
    // The gated layer persists one named `gate_evidence_gap` infrastructure
    // record (with backoff) before the evidence error propagates. At the
    // judging boundary that same shape must not accumulate a silent-repeat
    // streak and must not be re-recorded/bounded into `cannot_judge`/aborted
    // after three repeats.
    let db = Db::new("evidence_gap_repeat");
    let mission = db
        .store
        .mission_add("eg", &json!(["/data01/evidence-gap"]), "human")
        .expect("mission");
    let scenarios = scratch_dir("spawn-eg-scenarios");
    db.store
        .mission_configure(
            mission,
            Some(&scenarios.to_string_lossy()),
            "gate",
            None,
            None,
            &[],
        )
        .expect("configure");
    let task = db.reported_task(mission, "w");
    let silent = super::SilentRepeatTracker::new();
    let error = "gate verdict lacks verified test evidence for Test(cargo test -p spawn-cli --test verify_chain)".to_string();

    let limit = super::SILENT_REPEAT_LIMIT as usize;
    for _ in 0..super::SILENT_REPEAT_LIMIT {
        // What Judge::gated records immediately when the evidence check fails.
        db.record(&json!({
            "type": "task.gated", "id": task, "revision": 0, "verdict": "host_fault",
            "base": "b1", "evidence": super::GATE_EVIDENCE_GAP,
            "missing_evidence": error, "reason": error, "backoff_ms": 300_000,
            "escalate": false
        }));
        judge_aborted(&db, task, "b1", mission, &silent, || Err(error.clone()));
    }

    let verdicts = db.verdicts(task);
    assert_eq!(
        verdicts,
        vec!["host_fault"; limit],
        "each surfaced attempt is the named fault; the boundary adds no abort or second record"
    );
    let records = db.control_records("task.gated");
    let gap_records = records
        .iter()
        .filter(|r| r["id"] == task && r["evidence"] == super::GATE_EVIDENCE_GAP)
        .count();
    assert_eq!(gap_records, limit);
    assert!(
        records
            .iter()
            .all(|r| r["evidence"] != "cannot_judge" || r["scenario"] != "integrator-silent-repeat"),
        "the generic silent-repeat bound must not fire for an evidence gap"
    );
    let _ = std::fs::remove_dir_all(&scenarios);
}

fn assert_gate_room_shown(db: &Db, mission: i64) {
    let health = db.store.fleet_health().expect("health");
    assert!(health.get("attention").is_none());
    let row = health["gate_room"]
        .as_array()
        .and_then(|ms| ms.iter().find(|r| r["mission"] == mission))
        .expect("gate room");
    let fold = db.gated(mission);
    assert_eq!(row["task"].as_i64(), fold.gate_room_task);
    assert_eq!(row["waits"].as_u64(), Some(u64::from(fold.gate_room_waits)));
    assert_eq!(row["escalated"].as_bool(), Some(fold.gate_room_escalated));
    assert_eq!(row["since_ms"].as_i64(), fold.gate_room_since_ms);
    assert_eq!(row["last_ms"].as_i64(), fold.gate_room_last_ms);
}

fn gate_room_plan(db: &Db, tag: &str) -> crate::dispatch::Plan {
    let records = db.store.gate_room_escalations().expect("escalations");
    let items =
        crate::disk::gate_room_escalations(records.as_array().map_or(&[][..], Vec::as_slice));
    let supervisor: crate::dispatch::Facts = serde_json::from_value(json!({
        "session_id": "session_supervisor", "agent_id": "agent_supervisor", "told": [tag],
    }))
    .unwrap();
    crate::dispatch::decide_with(
        &[supervisor],
        &crate::deliver::Work::default(),
        &items,
        false,
        0,
        "spawn",
    )
}

#[test]
fn no_room_counts_toward_no_halt_and_a_real_abort_still_does() {
    let (base, source, scenarios, _) = world("no-room-fold", "exit 1\n");
    let db = Db::new("no_room_fold");
    let mission = db.gated_mission(&source, &scenarios);
    let task = db.reported_task(mission, "w");
    let no_room = |escalate: bool| {
        json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "no_room",
               "reason": "no room to judge now", "free_kb": 1024, "min_gb": 10,
               "tmpdir": "/data/tmp", "log": "! gate: short", "escalate": escalate})
    };
    db.record(&json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "aborted", "reason": "a gate that died"}));
    for _ in 0..4 {
        db.record(&no_room(false));
    }
    db.record(&no_room(true));
    let after = db.gated(mission);
    assert_eq!(
        (
            after.gate_aborts,
            after.gate_rejections,
            after.gate_room_waits
        ),
        (1, 0, 5)
    );
    assert!(
        after.gate_room_escalated
            && after.gate_room_since_ms.is_some()
            && after.gate_room_last_ms.is_some()
    );
    assert_eq!(
        after.tasks[0].state,
        spawn_core::mission::TaskState::Reported
    );
    assert!(after.halted.is_none() && after.gate_room_task == Some(task));
    assert_gate_room_shown(&db, mission);
    let esc = db.store.gate_room_escalations().expect("escalations");
    assert_eq!(esc.as_array().map(Vec::len), Some(1));
    assert_eq!(
        (&esc[0]["mission"], &esc[0]["free_kb"]),
        (&json!(mission), &json!(1024))
    );
    let tag = format!("host gate-room-{}", esc[0]["event_id"]);
    let digest = |key: &str, ok: bool| {
        db.admin()
            .execute(
                "insert into spawn_commands (principal, idempotency_key, agent_id, session_id, action, state, succeeded, created_at_ms)
                 values ('spawn-dispatch', $1, 'agent_supervisor', 'session_supervisor',
                         jsonb_build_object('type', 'input', 'text', 'digest', 'tags', jsonb_build_array($2::text)),
                         'finished', $3, 0)",
                &[&key, &tag, &ok],
            )
            .unwrap();
    };
    digest("dispatch-digest-failed", false);
    assert_eq!(
        db.store
            .gate_room_escalations()
            .unwrap()
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    digest("dispatch-digest-told", true);
    let plan = gate_room_plan(&db, &tag);
    assert!(plan.pending.is_empty());
    let told: Vec<String> = plan
        .told
        .iter()
        .map(crate::dispatch::Escalation::tag)
        .collect();
    assert_eq!(told, [tag.as_str()]);
    assert!(
        db.store
            .integrator_record(&json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "no_room", "reason": "?"}))
            .is_err()
    );
    for _ in 0..2 {
        db.record(&json!({"type": "task.gated", "id": task, "revision": 0, "verdict": "aborted", "reason": "bind dir missing"}));
    }
    let after = db.gated(mission);
    assert_eq!((after.gate_aborts, after.gate_room_waits), (3, 0));
    assert!(after.gate_room_since_ms.is_none() && !after.gate_room_escalated);
    let plan = gate_room_plan(&db, &tag);
    assert!(plan.told.is_empty() && plan.pending.is_empty());
    assert_gate_room_shown(&db, mission);
    assert!(super::halt_reason(&after, 0).is_some_and(|r| r.contains("aborts")));
    cleanup_paths(&[&base]);
}

#[test]
fn a_gate_left_running_is_adopted_judged_once_and_lands_once() {
    if !crate::gate::units_available() {
        eprintln!("no systemd user manager answers here: not tried");
        return;
    }
    let marks = scratch_dir("spawn-adopt-marks");
    let _release = Release(marks.clone());
    let (base, source, scenarios, first) = world("adopt", &holding_gate(&marks));
    let units = StopUnits(base.join("host"));
    let first = first.with_units(true);
    let second = Integrator::new(
        base.join("host"),
        first.judge.gate.clone(),
        test_gate_env(),
        room_to_spare(),
        super::DEFAULT_GATES,
    )
    .with_units(true);
    let db = Db::new("adopt_gate");
    let (mission, _, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");
    first.pass_on(&db.store).expect("first pass");
    wait_started(&marks, 1);
    for _ in 0..3 {
        second.pass_on(&db.store).expect("second pass");
    }
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(started(&marks).len(), 1);
    assert_eq!(second.running.borrow().len(), 1);
    assert_eq!(
        second.running.borrow()[0].judging,
        first.running.borrow()[0].judging
    );
    std::fs::write(marks.join("release"), "").expect("release");
    first.settle();
    second.settle();
    assert_eq!(db.mission(mission)["tasks"][0]["state"], "landed");
    let records = db.control_records("task.gated");
    let landed = db.control_records("task.landed");
    assert_eq!((records.len(), landed.len()), (1, 1));
    assert_eq!(records[0]["verdict"], "accepted");
    assert_eq!(
        records.iter().filter(|r| r["verdict"] == "aborted").count(),
        0
    );
    assert_eq!(db.gated(mission).gate_aborts, 0);
    assert_eq!(landed[0]["judging"], records[0]["judging"]);
    assert_eq!(
        std::fs::read_dir(base.join("host").join(super::judging::DIRECTORY))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(started(&marks).len(), 1);
    drop(units);
    cleanup_paths(&[&base, &marks]);
}

#[test]
fn a_d6_landing_candidate_is_in_the_mirror_when_the_gate_starts() {
    let gate = "git --git-dir=\"$1\" cat-file -e \"$3^{commit}\" || exit 3\n\
                printf '{\"verdict\":\"accepted\"}\\n' >\"$SPAWN_GATE_VERDICT\"\n\
                echo '{\"verdict\":\"accepted\"}'\n";
    let (base, source, scenarios, integrator) = world("d6-gate-candidate", gate);
    let db = Db::new("d6_gate_candidate");
    let mirror = mirror_of(&integrator, &source);
    let main = source_main(&source);
    let (mission, task, agent) = reported_w(&db, &source, &scenarios);
    let pushed = push_work(&base, &source, &agent, "work.txt");
    git(&[
        "--git-dir",
        &mirror,
        "fetch",
        "-q",
        &source,
        &format!("+refs/heads/spawn/{agent}:refs/heads/{agent}"),
    ])
    .expect("fetch branch");
    let repo = crate::sources::open_workspace_store_readonly(
        Path::new(&mirror),
        &integrator.judge.root,
        &db.store,
    )
    .expect("open D6");
    super::Judge::import_bare_d6(repo.d6_workspace(), Path::new(&mirror), "mission source")
        .expect("import D6");
    let row = db.gated(mission);
    let task_row = db.ready_task(task);
    integrator
        .judge
        .judge_pushed_using(
            &super::JudgeTask {
                store: &db.store,
                mirror: Path::new(&mirror),
                source: &source,
                main: &main,
                mission: &row,
                count: 0,
                task: &task_row,
                jobs: None,
                train: None,
            },
            Some(&pushed),
            |_, b, h, m| super::Judge::d6_landing_candidate(repo.d6_workspace(), b, h, m),
        )
        .expect("accepted");
    let rec = db.last_verdict();
    assert_eq!(
        (&rec["id"], &rec["verdict"]),
        (&json!(task), &json!("accepted"))
    );
    let cand = rec["candidate"].as_str().expect("candidate");
    git(&[
        "--git-dir",
        &mirror,
        "cat-file",
        "-e",
        &format!("{cand}^{{commit}}"),
    ])
    .expect("candidate in mirror");
    let temporary = git(&[
        "--git-dir",
        &mirror,
        "for-each-ref",
        "--format=%(refname)",
        "refs/d6-stage",
        "refs/spawn/border",
    ])
    .unwrap();
    assert!(temporary.trim().is_empty(), "{temporary}");
    cleanup_paths(&[&base]);
}

#[test]
fn a_sandbox_that_never_started_has_its_own_evidence() {
    let failure = crate::gate::GateFailure::HostFault {
        scenario: "sh build".to_string(),
        on: "sandbox".to_string(),
        runs: "never started".to_string(),
        reason: "sandbox: sh build in /w/candidate never started (bwrap exited 1: bwrap: \
                 Can't chdir to /w/candidate: Permission denied)"
            .to_string(),
        tree: Some(crate::gate::SandboxTree::Candidate),
        log: String::new(),
    };
    let rec = super::gate_host_fault_fields(&failure, 1, Duration::from_mins(1));
    assert_eq!(rec["evidence"], crate::gate::SANDBOX_NEVER_STARTED);
    assert_eq!(
        (&rec["fact"]["on"], &rec["fact"]["tree"]),
        (&json!("sandbox"), &json!("candidate"))
    );
    let reason = rec["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("host fault: the gate's sandbox never started sh build (sandbox: ")
            && reason.contains("Can't chdir"),
        "{reason}"
    );
}

#[test]
fn host_faults_past_the_cap_on_one_revision_count_as_aborts() {
    let gate = "echo '| == regression: check-tests.sh must still pass'\n\
                echo '| FAILED api::tests::one: error connecting to server: Connection refused (os error 111)'\n\
                echo '| stage gate rejected 5ms regression: check-tests.sh must still pass'\n\
                printf '{\"verdict\":\"rejected\",\"reason\":\"regression: check-tests.sh fails on the candidate\"}\\n' >\"$SPAWN_GATE_VERDICT\"\n";
    let (base, source, scenarios, mut integrator) = world("gate-fault-cap", gate);
    integrator.judge.host = super::HostSettings {
        server_log: None,
        backoff: Duration::from_secs(1),
        cap: 2,
    };
    let db = Db::new("gate_host_fault_cap");
    let (mission, task, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");
    let judge_once = |due: Option<i64>| {
        if let Some(due) = due {
            let left = due - super::now_ms();
            if left > 0 {
                std::thread::sleep(Duration::from_millis(u64::try_from(left).unwrap_or(0) + 50));
            }
        }
        pass_settle(&integrator, &db.store).expect("pass");
        db.last_verdict()
    };
    let first = judge_once(None);
    assert_eq!(first["verdict"], "host_fault", "{first}");
    let second = judge_once(first["due_ms"].as_i64());
    assert_eq!(second["verdict"], "host_fault", "{second}");
    assert_eq!(db.gated(mission).gate_aborts, 0);
    let third = judge_once(second["due_ms"].as_i64());
    assert_eq!(third["verdict"], "aborted", "{third}");
    let reason = third["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains(&format!(
            "task {task} has had 2 at report revision 0 on main {}",
            &source_main(&source)[..12]
        )) && reason.contains("SPAWN_GATE_HOST_FAULT_CAP allows is 2")
            && reason.contains("counts as an abort")
            && reason.contains("is a connection error to the test database")
            && !reason.contains("judged again"),
        "{reason}"
    );
    assert_eq!(third["host_fault"]["evidence"], "failures");
    assert_eq!(
        third["host_fault"]["failures"][0]["test"],
        "api::tests::one"
    );
    assert!(third["log"].is_string());
    let after = db.gated(mission);
    assert_eq!((after.gate_aborts, after.gate_host_faults), (1, 0));
    assert_eq!(
        after.tasks[0].state,
        spawn_core::mission::TaskState::Reported
    );
    db.admin()
        .execute(
            "update mission_missions set gate_abort_due_ms = null where id = $1",
            &[&mission],
        )
        .unwrap();
    let fourth = judge_once(None);
    assert_eq!(fourth["verdict"], "aborted");
    assert_eq!(db.gated(mission).gate_aborts, 2);
    assert_eq!(
        db.store
            .task_host_faults(task, 0, &source_main(&source))
            .unwrap(),
        2
    );
    assert_eq!(super::host_fault_cap(None), 3);
    assert_eq!(super::host_fault_cap(Some(" 5 ")), 5);
    assert_eq!(super::host_fault_cap(Some("0")), 3);
    assert_eq!(super::host_fault_cap(Some("x")), 3);
    cleanup_paths(&[&base]);
}

fn owner_commit_files(base: &Path, source: &str, files: &[(&str, &str)], subject: &str) -> String {
    let clone = base.join(format!("owner-files-{}", subject.len()));
    let clone_s = clone.to_string_lossy().to_string();
    let _ = std::fs::remove_dir_all(&clone);
    git(&["clone", "-q", source, &clone_s]).expect("owner clone");
    for (file, text) in files {
        let p = clone.join(file);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    super::tests::commit_in(&clone_s, subject);
    let commit = git(&["-C", &clone_s, "rev-parse", "HEAD"]).unwrap();
    let reference = super::owner::owner_ref(&commit);
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        "origin",
        &format!("{commit}:{reference}"),
    ])
    .unwrap();
    commit
}

fn request_gated_owner_push(db: &Db, base: &Path, source: &str) -> (String, i64) {
    let commit = owner_commit_files(
        base,
        source,
        &[
            ("scenarios/protected", "scenarios/\n"),
            ("scenarios/check-contract.sh", "exit 0\n"),
            ("CONTRACT.md", "v1\n"),
        ],
        "owner: the contract",
    );
    let req_opts = spawn_postgres::PushRequest {
        gated: true,
        reason: Some("the contract, v1".to_string()),
        ..Default::default()
    };
    let request = db
        .store
        .source_push_request(
            source,
            &commit,
            &super::owner::owner_ref(&commit),
            &req_opts,
        )
        .unwrap();
    (commit, request)
}

#[test]
fn a_gated_owner_push_is_judged_after_the_running_gate_and_before_the_next_task() {
    let marks = scratch_dir("spawn-owner-gated");
    let release = Release(marks.clone());
    let seen = marks.to_string_lossy().to_string();
    let gate = gate_holding_then(
        &marks,
        &format!(
            "echo \"$4\" >>'{seen}/scenarios-given'\ncat \"$4/protected\" >>'{seen}/protected-seen'\n"
        ),
        r#"{"verdict":"accepted"}"#,
        0,
    );
    let (base, source, scenarios, integrator) = world("owner-gated", &gate);
    let db = Db::new("owner_gated");
    let m0 = source_main(&source);
    let (mission, _, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");
    let _ = std::fs::remove_file(marks.join("release"));
    integrator.pass_on(&db.store).expect("a pass");
    assert_eq!(wait_started(&marks, 1).len(), 1);
    let (commit, request) = request_gated_owner_push(&db, &base, &source);
    let second = db.reported_task(mission, "w2");
    push_work(
        &base,
        &source,
        &db.task_field(mission, second, "agent_id"),
        "second.txt",
    );
    integrator.pass_on(&db.store).expect("pass while running");
    assert_eq!((source_main(&source), started(&marks).len()), (m0, 1));
    std::fs::write(marks.join("release"), "").unwrap();
    integrator.settle();
    let landed = db.control_records("task.landed");
    assert_eq!(landed.len(), 1);
    let landing = landed[0]["to"].as_str().unwrap().to_string();
    integrator.pass_on(&db.store).expect("pass after gate");
    assert_eq!(
        integrator
            .running
            .borrow()
            .iter()
            .map(|g| g.owner)
            .collect::<Vec<_>>(),
        vec![Some(request)]
    );
    integrator.settle();
    let (judged, moved, now) = (
        started(&marks),
        db.control_records("source.moved"),
        source_main(&source),
    );
    assert_eq!((judged.len(), moved.len()), (2, 1));
    assert_eq!(
        (
            &moved[0]["request"],
            &moved[0]["from"],
            &moved[0]["verdict"],
            &moved[0]["to"]
        ),
        (
            &json!(request),
            &json!(landing),
            &json!("accepted"),
            &json!(now)
        )
    );
    assert_eq!(
        (
            &judged[1],
            parent(&[&source], &now, 1),
            parent(&[&source], &now, 2)
        ),
        (&now, landing, commit)
    );
    let given_text = std::fs::read_to_string(marks.join("scenarios-given")).unwrap();
    let given: Vec<&str> = given_text.lines().collect();
    assert_eq!(given.len(), 2);
    assert_ne!(given[1], scenarios.to_string_lossy());
    assert!(Path::new(given[1]).ends_with("scenarios") && !Path::new(given[1]).exists());
    assert_eq!(
        std::fs::read_to_string(marks.join("protected-seen")).unwrap(),
        ""
    );
    assert!(db.verdicts(second).is_empty());
    pass_settle(&integrator, &db.store).expect("next pass");
    assert_eq!(db.verdicts(second), vec!["accepted"]);
    assert_eq!(started(&marks)[2].len(), 40);
    assert_eq!(parent(&[&source], &source_main(&source), 1), now);
    drop(release);
    cleanup_paths(&[&base, &marks]);
}

#[test]
fn two_tasks_in_same_mission_do_not_ping_pong_past_host_fault_backoff() {
    let marks = scratch_dir("spawn-pingpong-marks");
    let gate = format!(
        "echo \"$3\" >>'{}/started'\n\
         echo '| == regression: check-tests.sh must still pass'\n\
         echo '| FAILED api::tests::one: error connecting to server: Connection refused (os error 111)'\n\
         echo '| stage gate rejected 5ms regression: check-tests.sh must still pass'\n\
         printf '{{\"verdict\":\"rejected\",\"reason\":\"regression: check-tests.sh fails on the candidate\"}}\\n' >\"$SPAWN_GATE_VERDICT\"\n",
        marks.display()
    );
    let (base, source, scenarios, mut integrator) = world("host-fault-pingpong", &gate);
    integrator.judge.host = super::HostSettings {
        server_log: None,
        backoff: Duration::from_hours(1),
        cap: 5,
    };
    let db = Db::new("host_fault_pingpong");
    let (mission, task_a, agent_a) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent_a, "work_a.txt");
    let task_b = db.reported_task(mission, "w2");
    let agent_b = db.task_field(mission, task_b, "agent_id");
    push_work(&base, &source, &agent_b, "work_b.txt");

    pass_settle(&integrator, &db.store).expect("first pass");
    let first = db.last_verdict();
    assert_eq!(first["verdict"], "host_fault", "{first}");
    assert_eq!(first["id"], task_a);
    assert!(
        first["gate_ms"].as_i64().is_some_and(|ms| ms >= 0),
        "host_fault task.gated must carry integer gate_ms: {first}"
    );
    let after_first = db.gated(mission);
    assert_eq!(after_first.gate_host_task, Some(task_a));
    let due = after_first.gate_host_due_ms.expect("due_ms set");
    assert_eq!(started(&marks).len(), 1);

    // Second pass immediately before due_ms: task B must NOT run, must NOT overwrite
    // gate_host_task, and must NOT unlock task A.
    pass_settle(&integrator, &db.store).expect("second pass");
    assert_eq!(
        started(&marks).len(),
        1,
        "task B must not bypass mission host_fault backoff"
    );
    assert!(db.verdicts(task_b).is_empty());
    let after_second = db.gated(mission);
    assert_eq!(after_second.gate_host_task, Some(task_a));
    assert_eq!(after_second.gate_host_due_ms, Some(due));
    cleanup_paths(&[&base, &marks]);
}

#[test]
fn missing_controller_gate_binary_backs_off_as_cannot_judge_with_zero_gate_ms() {
    let (base, source, _scenarios, mut integrator) = world("missing-pack-bin", "exit 0\n");
    let controller = base.join("controller");
    let scenarios = controller.join("rsi/scenarios");
    std::fs::create_dir_all(&scenarios).expect("scenarios");
    std::fs::write(
        controller.join(".controller"),
        format!("{}\n", "a".repeat(40)),
    )
    .expect(".controller");
    std::fs::write(controller.join("Cargo.lock"), "version = 3\n").expect("Cargo.lock");
    let artifacts = base.join("artifacts");
    let results = base.join("results");
    let cargo_home = base.join("cargo");
    std::fs::create_dir_all(&artifacts).expect("artifacts");
    std::fs::create_dir_all(&results).expect("results");
    std::fs::create_dir_all(cargo_home.join("registry")).expect("cargo registry");

    integrator.judge.remote = super::remote::Route::Nodes(Arc::new(super::remote::Primary::new(
        super::remote::PrimarySettings {
            fallback: super::remote::Fallback::RemoteRequired,
            believe_reject: true,
            spool: super::remote::Spool::Shared { artifacts, results },
            cargo_home,
            queue_wait: Duration::from_secs(5),
            every: Duration::from_millis(20),
            limit: Duration::from_secs(30),
        },
        base.join("remote-work"),
    )));

    let db = Db::new("missing_pack_bin");
    let (mission, task, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");

    pass_settle(&integrator, &db.store).expect("pass");
    let rec = db.last_verdict();
    assert_eq!(rec["id"], task);
    assert_eq!(
        rec["verdict"], "host_fault",
        "deterministic missing gate binary must route to host_fault, not rapid abort: {rec}"
    );
    assert_eq!(rec["evidence"], "cannot_judge", "{rec}");
    assert_eq!(rec["scenario"], "controller-pack", "{rec}");
    assert_eq!(
        rec["gate_ms"], 0,
        "unqueued local failure must write gate_ms=0: {rec}"
    );
    assert!(
        rec["backoff_ms"].as_i64().is_some_and(|ms| ms >= 300_000),
        "must start at host_fault 5m backoff instead of 15s abort backoff: {rec}"
    );
    assert!(
        rec["cause"]
            .as_str()
            .is_some_and(|c| c.contains("carries no gate binary")),
        "{rec}"
    );
    let after = db.gated(mission);
    assert_eq!(after.gate_aborts, 0);
    assert_eq!(after.gate_host_faults, 1);
    assert!(after.halted.is_none());

    // Immediate retry is held by mission-wide host_wait (no 15s/60s rapid loop).
    pass_settle(&integrator, &db.store).expect("held pass");
    assert_eq!(db.control_records("task.gated").len(), 1);

    // After due_ms passes, the 2nd deterministic failure escalates at 10m backoff without halting.
    db.admin()
        .execute(
            "update mission_missions set gate_host_due_ms = 0 where id = $1",
            &[&mission],
        )
        .unwrap();
    integrator.reads.replace(super::reads::PassReads::default());
    pass_settle(&integrator, &db.store).expect("second pass");
    let second = db.last_verdict();
    assert_eq!(second["verdict"], "host_fault", "{second}");
    assert_eq!(second["escalate"], true, "{second}");
    assert_eq!(second["backoff_ms"], 600_000, "{second}");
    assert_eq!(second["gate_ms"], 0, "{second}");
    assert_eq!(db.gated(mission).gate_aborts, 0);
    cleanup_paths(&[&base]);
}

#[test]
fn unqueued_remote_refusal_and_aborted_gate_always_record_integer_gate_ms() {
    let (base, source, scenarios, mut integrator) = world("gate-ms-aborted", "exit 3\n");
    integrator.judge.remote = super::remote::Route::Refused("remote spool unavailable".to_string());
    let db = Db::new("gate_ms_aborted");
    let (mission, task, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");

    pass_settle(&integrator, &db.store).expect("unqueued remote_required host_fault");
    let first = db.last_verdict();
    assert_eq!(first["id"], task);
    assert_eq!(first["verdict"], "host_fault", "{first}");
    assert_eq!(first["evidence"], "cannot_judge", "{first}");
    assert_eq!(
        first["gate_ms"], 0,
        "unqueued remote refusal must record gate_ms=0: {first}"
    );

    // Clear host-fault backoff and run locally with a gate that exits 3 (real aborted run).
    db.admin()
        .execute(
            "update mission_missions set gate_host_due_ms = null where id = $1",
            &[&mission],
        )
        .unwrap();
    integrator.judge.remote = super::remote::Route::Here;
    pass_settle(&integrator, &db.store).expect("local aborted run");
    let second = db.last_verdict();
    assert_eq!(second["verdict"], "aborted", "{second}");
    assert!(
        second["gate_ms"].as_i64().is_some_and(|ms| ms >= 0),
        "local aborted run must record integer gate_ms: {second}"
    );
    cleanup_paths(&[&base]);
}

fn push_empty_work(base: &Path, source: &str, agent: &str, tag: &str) {
    let clone = base.join(format!("empty-{tag}"));
    let clone_s = clone.to_string_lossy().to_string();
    git(&["clone", "-q", source, &clone_s]).expect("clone");
    git(&[
        "-C",
        &clone_s,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "--allow-empty",
        "--no-gpg-sign",
        "-qm",
        "empty",
    ])
    .expect("empty commit");
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        "origin",
        &format!("HEAD:refs/heads/spawn/{agent}"),
    ])
    .expect("push empty branch");
}

#[test]
fn zero_diff_objective_tasks_never_land_empty_merge_commits() {
    let gate = "printf '{\"verdict\":\"accepted\"}\\n' >\"$SPAWN_GATE_VERDICT\"\n\
                echo '{\"verdict\":\"accepted\"}'\n";
    let (base, source, scenarios, integrator) = world("zero-diff-obj", gate);
    std::fs::write(scenarios.join("001.sh"), "#!/bin/sh\nexit 0\n").expect("scenario");
    let db = Db::new("zero_diff_obj");
    let base_main = source_main(&source);
    let mirror = mirror_of(&integrator, &source);

    let run = |tag: &str, objective: Option<i32>, scenario: Option<&str>, file: Option<&str>| {
        let (mission, task_id, agent) = reported_w(&db, &source, &scenarios);
        if let Some(file) = file {
            push_work(&base, &source, &agent, file);
        } else {
            push_empty_work(&base, &source, &agent, tag);
        }
        let branch_ref = format!("refs/heads/spawn/{agent}");
        git(&[
            "--git-dir",
            &mirror,
            "fetch",
            "-q",
            &source,
            &format!("+{branch_ref}:{branch_ref}"),
        ])
        .expect("fetch branch into mirror");
        let scen_opt = scenario.map(str::to_string);
        db.admin()
            .execute(
                "update mission_tasks set objective = $2, scenario = $3 where id = $1",
                &[&task_id, &objective, &scen_opt],
            )
            .unwrap();
        let row = db.gated(mission);
        let mut task_row = db.ready_task(task_id);
        task_row.objective = objective.map(|v| u32::try_from(v).unwrap());
        task_row.scenario = scen_opt;
        integrator
            .judge
            .judge_pushed_using(
                &super::JudgeTask {
                    store: &db.store,
                    mirror: Path::new(&mirror),
                    source: &source,
                    main: &base_main,
                    mission: &row,
                    count: 0,
                    task: &task_row,
                    jobs: None,
                    train: None,
                },
                Some(&branch_ref),
                super::landing_candidate,
            )
            .expect("judged");
        task_id
    };

    // 1. Objective without a scenario and no diff: rejected before gating, main unmoved.
    let t1 = run("no-scenario", Some(1), None, None);
    let r1: Vec<Value> = db
        .control_records("task.gated")
        .into_iter()
        .filter(|r| r["id"] == t1)
        .collect();
    assert_eq!(r1.len(), 1, "{r1:?}");
    assert_eq!(r1[0]["verdict"], json!("rejected"));
    assert_eq!(
        r1[0]["reason"],
        json!("the work changes nothing on main"),
        "{r1:?}"
    );

    // 2. Non-recurring objective with a passing scenario on the base: solved on base, no landing.
    let cancelled_before = db.control_records("task.cancelled").len();
    let t2 = run("with-scenario", Some(1), Some("001.sh"), None);
    assert!(
        db.control_records("task.cancelled")[cancelled_before..]
            .iter()
            .any(|r| r["id"] == t2 && r["solved"].is_i64()),
        "expected solved task.cancelled for task {t2}"
    );
    let solved = db.control_records("objective.solved");
    assert_eq!(solved.len(), 1, "{solved:?}");
    assert_eq!(solved[0]["objective"], json!(1));
    assert!(db.control_records("task.landed").is_empty());
    assert_eq!(source_main(&source), base_main);

    // 3. A real diff on an objective task still lands normally.
    let t3 = run(
        "real-diff",
        Some(2),
        Some("001.sh"),
        Some("real-change.txt"),
    );
    let landed = db.control_records("task.landed");
    assert_eq!(landed.len(), 1, "task {t3} should land: {landed:?}");
    assert_ne!(source_main(&source), base_main);

    cleanup_paths(&[&base]);
}
