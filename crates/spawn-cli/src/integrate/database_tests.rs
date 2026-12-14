#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::Integrator;

use crate::sources::test_git as git;

use serde_json::{Value, json};

use spawn_postgres::PostgresStore;

use std::path::{Path, PathBuf};

use std::sync::Arc;

struct Db {
    store: Arc<PostgresStore>,
    url: String,
    schema: spawn_postgres::testing::TestSchema,
}

impl Db {
    fn new(case: &str) -> Self {
        // Dropped after the store (declared after it), when the test passes (P19).
        let schema = spawn_postgres::testing::TestSchema::new(case);
        let url = schema.url().to_string();
        let store = PostgresStore::connect_in_schema_with_options(
            &url,
            &schema,
            &spawn_postgres::testing::test_connect_options(),
        )
        .expect("connect");
        Self {
            store: Arc::new(store),
            url,
            schema,
        }
    }
    /// An owner connection in the schema.
    fn admin(&self) -> postgres::Client {
        let mut client =
            postgres::Client::connect(&self.url, postgres::NoTls).expect("admin connection");
        client
            .batch_execute(&format!("set search_path to {}", self.schema))
            .expect("schema");
        client
    }
    /// A mission its gate alone accepts, on `source`.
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
    /// A task of `mission` for `worker`, delivered and reported.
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
        let board = self.store.mission_board(50).expect("board");
        board["missions"]
            .as_array()
            .expect("missions")
            .iter()
            .find(|mission| mission["id"] == id)
            .cloned()
            .expect("the mission")
    }
}

/// A bare source with one commit on main, under a fresh directory, and
/// an integrator whose workspace root is beside it: `(base, source,
/// scenarios, integrator)`.
fn world(tag: &str, gate: &str) -> (PathBuf, String, PathBuf, Integrator) {
    let base = std::env::temp_dir().join(format!("spawn-db-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    super::tests::commit_in(&seed_path, "base");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_path, &source]).expect("bare source");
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

/// The checks before a gate with their defaults, on a host with room to
/// spare: whatever this test host has, the stub gates run.
fn room_to_spare() -> crate::gate::Room {
    crate::gate::Room::from_env(|_| None).measured_by(
        |_| Some(u64::MAX),
        || Some(u64::MAX),
        |_| Ok(()),
    )
}

fn source_main(source: &str) -> String {
    git(&["--git-dir", source, "rev-parse", "refs/heads/main"]).expect("main")
}

/// The stub gates' environment: PATH only, for `sleep` and `cat`.
fn test_gate_env() -> Vec<(String, String)> {
    std::env::var("PATH")
        .map(|path| vec![("PATH".to_string(), path)])
        .unwrap_or_default()
}

/// `agent`'s work on `source`'s main, pushed as `spawn/<agent>`: one new
/// file. The pushed commit.
fn push_work(base: &Path, source: &str, agent: &str, file: &str) -> String {
    let clone = base.join(format!("agent-{file}"));
    let clone_path = clone.to_string_lossy().to_string();
    git(&["clone", "-q", source, &clone_path]).expect("clone");
    std::fs::write(clone.join(file), "work\n").expect("write");
    super::tests::commit_in(&clone_path, "work");
    git(&[
        "-C",
        &clone_path,
        "push",
        "-q",
        "origin",
        &format!("HEAD:refs/heads/spawn/{agent}"),
    ])
    .expect("push the agent's branch");
    git(&["-C", &clone_path, "rev-parse", "HEAD"]).expect("work")
}

/// The integrator's host-fault settings: an optional server log, the
/// base backoff and the cap before a revision aborts.
fn host_settings(
    server_log: Option<PathBuf>,
    backoff: std::time::Duration,
    cap: u32,
) -> super::HostSettings {
    super::HostSettings {
        server_log,
        backoff,
        cap,
    }
}

/// A gate that notes the candidate it judges in `<marks>/started`, then
/// holds until `<marks>/release` exists, and accepts.
fn holding_gate(marks: &Path) -> String {
    let marks = marks.to_string_lossy();
    format!(
        "echo \"$3\" >>'{marks}/started'\n\
             while [ ! -e '{marks}/release' ]; do sleep 0.05; done\n\
             printf '{{\"verdict\":\"accepted\"}}\\n' >\"$SPAWN_GATE_VERDICT\"\n"
    )
}

/// Releases the holding gates when a test ends, a failed one too, so no
/// stub gate outlives it.
struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::write(self.0.join("release"), "");
    }
}

/// Stops the gate units of one test's integrators when the test ends, a
/// failed one too: a unit outlives the test that started it (gate v2
/// step 2). Only that test's: the units its judgings under the root
/// name (a unit is named after its private directory,
/// `<root>/judgings/<id>/<unit>`), never every unit of the test process.
/// The suite runs its tests on threads of one process, so the units of
/// tests running beside it share its pid: a pid-wide stop at the end of
/// one test killed the gate another was still waiting on, whose
/// adopter then found the runner gone without a status (P24).
struct StopUnits(PathBuf);

impl Drop for StopUnits {
    fn drop(&mut self) {
        let judgings = self.0.join(super::judging::DIRECTORY);
        for judging in std::fs::read_dir(&judgings).into_iter().flatten().flatten() {
            for private in std::fs::read_dir(judging.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = private.file_name().to_string_lossy().to_string();
                if !name.starts_with("spawn-gate-") {
                    continue;
                }
                let _ = std::process::Command::new("systemctl")
                    .args(["--user", "stop", "--", &format!("{name}.service")])
                    .stderr(std::process::Stdio::null())
                    .status();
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

/// Wait until `count` gates started (a gate starts on its own thread).
fn wait_started(marks: &Path, count: usize) -> Vec<String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let started = started(marks);
        if started.len() >= count || std::time::Instant::now() > deadline {
            return started;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Remove several scratch directories, ignoring missing/already-gone
/// ones, as the test endings do.
fn cleanup_paths(paths: &[&Path]) {
    for path in paths {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// One pass and, when it succeeds, settle its gates. Returns the pass
/// error so each call site keeps its own `.expect("…")` message and the
/// panic-before-settle order of the two separate statements.
trait PassSettle {
    fn pass_settle(&self, store: &Arc<PostgresStore>) -> Result<(), String>;
}

impl PassSettle for Integrator {
    fn pass_settle(&self, store: &Arc<PostgresStore>) -> Result<(), String> {
        self.pass_on(store)?;
        self.settle();
        Ok(())
    }
}

/// Sleep until a host-fault backoff `due` instant is reached, plus the
/// same 50 ms grace the round loops use; no-op when already due or None.
fn wait_until_due(due: Option<i64>) {
    if let Some(due) = due {
        let left = due - super::now_ms();
        if left > 0 {
            std::thread::sleep(std::time::Duration::from_millis(
                u64::try_from(left).unwrap_or(0) + 50,
            ));
        }
    }
}

/// The gate's environment names the shared test server (this test's
/// own), so every gate that gets a test database shares it and
/// `--gates` bounds them.
fn on_the_shared_server(integrator: &mut Integrator) {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
    integrator
        .judge
        .gate_env
        .push(("SPAWN_TEST_DATABASE_URL".to_string(), url));
}

fn agent_of(db: &Db, mission: i64, task: i64) -> String {
    db.mission(mission)["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .find(|row| row["id"] == task)
        .and_then(|row| row["agent_id"].as_str())
        .expect("the task's agent")
        .to_string()
}

/// The canonical one-task gate fixture: a gated mission over `source` and
/// `scenarios`, one reported `w` task, and that task's agent id.
fn reported_w(db: &Db, source: &str, scenarios: &Path) -> (i64, i64, String) {
    let mission = db.gated_mission(source, scenarios);
    let task = db.reported_task(mission, "w");
    let agent = agent_of(db, mission, task);
    (mission, task, agent)
}

/// An empty directory for a holding gate's marks.
fn fresh_marks(name: &str) -> PathBuf {
    let marks = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&marks);
    std::fs::create_dir_all(&marks).expect("marks");
    marks
}

/// A fresh per-process scratch directory `<temp>/<prefix>-<pid>`, cleared
/// and created, for tests that manage their own `runs`/logs tree.
fn scratch_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The integrator's mirror of `source`.
fn mirror_of(integrator: &Integrator, source: &str) -> String {
    crate::sources::ensure_mirror(&integrator.judge.root, Some(source))
        .expect("mirror")
        .to_string_lossy()
        .to_string()
}

/// Open the mirror's read-only D6 store and import its bare git history as
/// the "mission source" project, returning the opened store.
fn import_mirror_d6(
    mirror: &str,
    root: &Path,
    pg: &Arc<PostgresStore>,
) -> spawn_host::LocalWorkspaceStore {
    let repo = crate::sources::open_workspace_store_readonly(Path::new(mirror), root, pg)
        .expect("open the mission's D6 store");
    let d6 = repo.d6_workspace();
    spawn_host::GitBorderAdapter::new()
        .import_bare_repo(
            d6.store(),
            d6.ledger().as_ref(),
            d6.project_name(),
            Path::new(mirror),
            "mission source",
        )
        .expect("import the mirror into D6");
    repo
}

/// Fetch the source's `spawn/<agent>` branch into the mirror's own
/// `refs/heads/<agent>` ref.
fn fetch_agent_branch(mirror: &str, source: &str, agent: &str) {
    git(&[
        "--git-dir",
        mirror,
        "fetch",
        "-q",
        source,
        &format!("+refs/heads/spawn/{agent}:refs/heads/{agent}"),
    ])
    .expect("fetch the branch into the mirror");
}

/// A landing commit's parent `n` (1: the main it lands on, 2: the agent's
/// head), read from the first of `repos` that has the commit: a gate is
/// given the landing commit, one new merge per landing.
fn parent(repos: &[&str], commit: &str, n: u8) -> String {
    repos
        .iter()
        .find_map(|repo| git(&["--git-dir", repo, "rev-parse", &format!("{commit}^{n}")]).ok())
        .unwrap_or_else(|| panic!("no parent {n} of {commit} in {repos:?}"))
}

/// Gates run per mission, concurrently: mission A has two ready tasks,
/// B one on a source of its own, and D one on A's source; three gates
/// may run. The first pass starts A's first task and B's, and nothing
/// else through any number of passes although a gate is free: A's second
/// waits for A's first (a mission's tasks stay serial, each judged
/// against the main the one before left), and D for A's (they share the
/// mirror and main). Then D's runs, judged against the main A's first
/// left: it has waited since it was reported, A's second only since A's
/// first ended (the longest wait gets the gate). Then A's second.
#[test]
fn gates_run_per_mission_concurrently() {
    let marks = fresh_marks("spawn-db-gate-marks");
    let _release = Release(marks.clone());
    let (base_a, source_a, scenarios, mut integrator) =
        world("concurrent-a", &holding_gate(&marks));
    integrator.gates = 3;
    let (base_b, source_b, _, _) = world("concurrent-b", "exit 1\n");
    let db = Db::new("concurrent_gates");
    let a = db.gated_mission(&source_a, &scenarios);
    let b = db.gated_mission(&source_b, &scenarios);
    let d = db.gated_mission(&source_a, &scenarios);
    let a_one = db.reported_task(a, "a1");
    let a_two = db.reported_task(a, "a2");
    let b_task = db.reported_task(b, "b1");
    let d_task = db.reported_task(d, "d1");
    let pushed_a_one = push_work(&base_a, &source_a, &agent_of(&db, a, a_one), "a1.txt");
    let pushed_a_two = push_work(&base_a, &source_a, &agent_of(&db, a, a_two), "a2.txt");
    let pushed_b = push_work(&base_b, &source_b, &agent_of(&db, b, b_task), "b1.txt");
    let pushed_d = push_work(&base_a, &source_a, &agent_of(&db, d, d_task), "d1.txt");
    let hold = |count: usize| {
        for _ in 0..3 {
            pass_on_ok(&integrator, &db, "a pass while gates run");
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        let now = started(&marks);
        assert_eq!(now.len(), count, "nothing else starts: {now:?}");
        now
    };
    let release = || {
        std::fs::write(marks.join("release"), "").expect("release");
        integrator.settle();
        std::fs::remove_file(marks.join("release")).expect("hold again");
    };
    integrator.pass_on(&db.store).expect("the first pass");
    let (mirror_a, mirror_b) = (
        mirror_of(&integrator, &source_a),
        mirror_of(&integrator, &source_b),
    );
    let repos = [mirror_a.as_str(), mirror_b.as_str()];
    let mut first: Vec<String> = wait_started(&marks, 2)
        .iter()
        .map(|commit| parent(&repos, commit, 2))
        .collect();
    first.sort();
    let mut expected = vec![pushed_a_one.clone(), pushed_b.clone()];
    expected.sort();
    assert_eq!(first, expected, "A's first and B's, at once");
    hold(2);
    assert_eq!(db.mission(d)["tasks"][0]["state"], "reported");
    release();
    assert_eq!(
        parent(&[&source_b], &source_main(&source_b), 2),
        pushed_b,
        "B's landed"
    );
    let a_first_main = source_main(&source_a);
    assert_eq!(
        parent(&[&source_a], &a_first_main, 2),
        pushed_a_one,
        "A's first landed"
    );
    integrator.pass_on(&db.store).expect("the next pass");
    let second = wait_started(&marks, 3);
    assert_eq!(
        parent(&repos, &second[2], 2),
        pushed_d,
        "D's, the longest wait"
    );
    assert_eq!(
        parent(&repos, &second[2], 1),
        a_first_main,
        "judged against the main A's first left"
    );
    hold(3);
    release();
    assert_eq!(db.mission(d)["tasks"][0]["state"], "landed");
    let d_main = source_main(&source_a);
    integrator.pass_on(&db.store).expect("the pass after");
    let third = wait_started(&marks, 4);
    assert_eq!(parent(&repos, &third[3], 2), pushed_a_two, "A's second");
    assert_eq!(
        parent(&repos, &third[3], 1),
        d_main,
        "judged against the main D's left"
    );
    std::fs::write(marks.join("release"), "").expect("release");
    integrator.settle();
    assert!(
        db.mission(a)["tasks"]
            .as_array()
            .expect("tasks")
            .iter()
            .all(|row| row["state"] == "landed"),
        "{}",
        db.mission(a)
    );
    for base in [base_a, base_b, marks] {
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// A cap of one is one gate at a time across missions, as before.
#[test]
fn a_cap_of_one_gates_one_mission_at_a_time() {
    let marks = fresh_marks("spawn-db-gate-cap");
    let _release = Release(marks.clone());
    let (base_a, source_a, scenarios, mut integrator) = world("cap-one-a", &holding_gate(&marks));
    integrator.gates = 1;
    on_the_shared_server(&mut integrator);
    let (base_b, source_b, _, _) = world("cap-one-b", "exit 1\n");
    let db = Db::new("cap_one");
    let a = db.gated_mission(&source_a, &scenarios);
    let b = db.gated_mission(&source_b, &scenarios);
    let a_one = db.reported_task(a, "a1");
    let b_task = db.reported_task(b, "b1");
    let pushed_a_one = push_work(&base_a, &source_a, &agent_of(&db, a, a_one), "a1.txt");
    let pushed_b = push_work(&base_b, &source_b, &agent_of(&db, b, b_task), "b1.txt");
    integrator.pass_on(&db.store).expect("a pass");
    let (mirror_a, mirror_b) = (
        mirror_of(&integrator, &source_a),
        mirror_of(&integrator, &source_b),
    );
    let repos = [mirror_a.as_str(), mirror_b.as_str()];
    let heads = || -> Vec<String> {
        started(&marks)
            .iter()
            .map(|commit| parent(&repos, commit, 2))
            .collect()
    };
    integrator.pass_on(&db.store).expect("another pass");
    wait_started(&marks, 1);
    assert_eq!(heads(), vec![pushed_a_one.clone()]);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(heads(), vec![pushed_a_one], "B waits for the one gate");
    std::fs::write(marks.join("release"), "").expect("release");
    integrator.settle();
    integrator.pass_settle(&db.store).expect("the pass after");
    assert_eq!(heads().last(), Some(&pushed_b));
    assert_eq!(db.mission(b)["tasks"][0]["state"], "landed");
    for base in [base_a, base_b, marks] {
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// One event of `task`'s session at `at`, written straight into the log.
fn session_event(db: &Db, task: &super::Task, at: i64, name: &str, detail: &Value) {
    db.admin().execute("insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms)
                 values ($1, $2, 'test', jsonb_build_object('name', $3::text, 'detail', $4::jsonb),
                         (select coalesce(max(session_seq), 0) + 1 from spawn_events
                           where session_id = $2),
                         $5)",
        &[&task.agent_id, &task.session_id, &name, detail, &at],
    )
    .expect("write an event");
}

/// Tool calls every 30 s in `task`'s session from `from` to `to`, with
/// the Bridge's screen readings between them.
fn tool_work(db: &Db, task: &super::Task, from: i64, to: i64) {
    let mut at = from;
    let mut call = 0;
    while at < to {
        let id = json!({"tool_use_id": format!("toolu_{}_{call}", task.id)});
        session_event(db, task, at, "tool.started", &id);
        session_event(db, task, at + 10_000, "tool.completed", &id);
        session_event(db, task, at + 20_000, "screen.observed", &json!({}));
        at += 30_000;
        call += 1;
    }
}

/// The integrator's budget pass end to end, on the store: a task that
/// worked 13 minutes, then sat through a five-hour stop of the fleet,
/// is not aborted by the first pass after it (2026-11-07 23:05:46, task
/// 159); one that worked past its budget is, with the worker stopped.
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
    let gated = || -> super::Mission {
        let missions: Vec<super::Mission> =
            serde_json::from_value(db.store.gated_missions().expect("gated")).expect("missions");
        missions
            .into_iter()
            .find(|row| row.id == mission)
            .expect("the mission")
    };
    let now = spawn_core::time::Clock::now(&spawn_core::time::SystemClock).0;
    let min = 60_000;
    let stopped = assign_ephemeral(&db, mission, "worker_stopped").expect("assign");
    db.store.task_delivered(stopped, 1).expect("delivered");
    let delivered = now - 5 * 60 * min - 13 * min;
    db.admin()
        .execute(
            "update mission_tasks set delivered_at_ms = $2 where id = $1",
            &[&stopped, &delivered],
        )
        .expect("deliver five hours ago");
    let task = ready_task(&db, stopped);
    tool_work(&db, &task, delivered + 5_000, delivered + 13 * min);
    // The fleet stopped with a tool open; the restart's commands.
    session_event(
        &db,
        &task,
        delivered + 13 * min,
        "tool.started",
        &json!({"tool_use_id": "toolu_open"}),
    );
    session_event(&db, &task, now - min, "command.accepted", &json!({}));
    assert_eq!(
        Integrator::enforce_budget(&db.store, &gated()).expect("the pass"),
        Vec::<i64>::new(),
        "five hours of wall clock, about 20 minutes of work"
    );
    assert_eq!(task_state(&db, mission, stopped), "delivered");
    let overran = assign_ephemeral(&db, mission, "worker_overran").expect("assign");
    db.store.task_delivered(overran, 1).expect("delivered");
    let delivered = now - 70 * min;
    db.admin()
        .execute(
            "update mission_tasks set delivered_at_ms = $2 where id = $1",
            &[&overran, &delivered],
        )
        .expect("deliver 70 minutes ago");
    tool_work(&db, &ready_task(&db, overran), delivered + 5_000, now);
    assert_eq!(
        Integrator::enforce_budget(&db.store, &gated()).expect("the pass"),
        vec![overran]
    );
    assert_eq!(
        task_state(&db, mission, stopped),
        "delivered",
        "the stop still counts once"
    );
    assert_eq!(task_state(&db, mission, overran), "cancelled");
    let stops: i64 = db
        .admin()
        .query_one(
            "select count(*) from spawn_commands where idempotency_key = $1",
            &[&format!("integrate-abort-{overran}")],
        )
        .expect("the stop")
        .get(0);
    assert_eq!(stops, 1, "the worker is stopped");
}

/// An objective mission on no real source: a backlog of `objectives`,
/// an approved resident, `workers` slots and `budget`.
fn backlog_mission(
    db: &Db,
    base: &Path,
    name: &str,
    objectives: &[u32],
    workers: u32,
    budget: Option<&Value>,
) -> i64 {
    let backlog = base.join("backlog");
    let scenarios = base.join("scenarios");
    std::fs::create_dir_all(&backlog).expect("backlog");
    std::fs::create_dir_all(&scenarios).expect("scenarios");
    for id in objectives {
        std::fs::write(
            backlog.join(format!("{id:03}.json")),
            json!({"id": id, "title": format!("Objective {id}"), "prompt": "Do it."}).to_string(),
        )
        .expect("objective");
    }
    db.store
        .resident_propose(name, "Pursues objectives")
        .expect("propose");
    db.store.resident_approve(name).expect("approve");
    let mission = db
        .store
        .mission_add(
            name,
            &json!([base.join("source.git").to_string_lossy()]),
            "human",
        )
        .expect("add");
    db.store
        .mission_configure(
            mission,
            Some(&scenarios.to_string_lossy()),
            "gate",
            budget,
            Some(
                &json!({"backlog": backlog.to_string_lossy(), "resident": name,
                         "workers": workers}),
            ),
            &[],
        )
        .expect("configure");
    mission
}

/// The mission as the integrator reads it in a pass.
fn snapshot(db: &Db, mission: i64) -> super::Mission {
    let missions: Vec<super::Mission> =
        serde_json::from_value(db.store.gated_missions().expect("gated")).expect("missions");
    missions
        .into_iter()
        .find(|row| row.id == mission)
        .expect("the mission")
}

fn objective_task(db: &Db, mission: i64, objective: u32) -> super::Task {
    snapshot(db, mission)
        .tasks
        .into_iter()
        .find(|task| task.objective == Some(objective))
        .expect("the objective's task")
}

/// `task` delivered, reported, and sent back by `count` gate verdicts
/// `verdict`, from revision `from` on: a rejection, or a conflict of a
/// merge that left markers (main moved: not a failed attempt).
fn sent_back(db: &Db, task: i64, verdict: &str, from: i32, count: i32) {
    for revision in from..from + count {
        db.store.task_delivered(task, 1).expect("delivered");
        assert!(
            db.store
                .task_reported(task, "## Outcome\nhalf of it")
                .expect("reported")
        );
        let record = if verdict == "conflict" {
            json!({"type": "task.gated", "id": task, "revision": revision,
                   "verdict": "conflict", "merge": "marked", "base": "b",
                   "reason": "main conflicts with your branch"})
        } else {
            json!({"type": "task.gated", "id": task, "revision": revision,
                   "verdict": verdict, "base": "b", "note": "a check failed"})
        };
        db.record(&record);
    }
}

/// Assign an `ephemeral` task of `mission` to `worker` (the brief/model
/// the tests use), returning the id so the call site keeps its expect.
fn assign_ephemeral(
    db: &Db,
    mission: i64,
    worker: &str,
) -> Result<i64, spawn_core::port::StoreError> {
    db.store
        .task_assign(mission, "ephemeral", worker, "brief", "default")
}

/// The common reported-task setup: one gated mission, one reported `w`
/// task, its agent's `work.txt` pushed. Returns `(mission, task, agent)`.
fn seed_work(db: &Db, base: &Path, source: &str, scenarios: &Path) -> (i64, i64, String) {
    let mission = db.gated_mission(source, scenarios);
    let task = db.reported_task(mission, "w");
    let agent = agent_of(db, mission, task);
    push_work(base, source, &agent, "work.txt");
    (mission, task, agent)
}

/// `task.cancelled` records by spawn-integrate for `tasks` alone, each
/// with its worker stopped once.
fn yields_recorded(db: &Db, tasks: &[i64]) {
    let mut admin = db.admin();
    let yielded: Vec<(i64, String)> = admin
        .query(
            "select (kind -> 'detail' -> 'record' ->> 'id')::bigint,
                        kind -> 'detail' -> 'record' ->> 'by'
                   from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'
                  order by session_seq",
            &[],
        )
        .expect("the yields")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let expected: Vec<(i64, String)> = tasks
        .iter()
        .map(|task| (*task, "spawn-integrate".to_string()))
        .collect();
    assert_eq!(yielded, expected);
    let keys: Vec<String> = tasks
        .iter()
        .map(|task| format!("integrate-yield-{task}"))
        .collect();
    let stops: i64 = admin
        .query_one(
            "select count(*) from spawn_commands where idempotency_key = any($1)",
            &[&keys],
        )
        .expect("the stops")
        .get(0);
    assert_eq!(
        stops,
        i64::try_from(tasks.len()).expect("few"),
        "each worker stopped"
    );
}

/// The run of gate rejections as the store folds it: its length and the
/// objective all of it was (`gate_rejection_objective`), or none.
fn rejection_run(db: &Db, mission: i64) -> (u32, Option<u32>) {
    let row = snapshot(db, mission);
    (row.gate_rejections, row.gate_rejection_objective)
}

/// The `task.cancelled` record of `task`, as the store keeps it.
fn cancel_record(db: &Db, task: i64) -> Value {
    db.admin()
        .query_one(
            "select kind -> 'detail' -> 'record' from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.cancelled'
                    and kind -> 'detail' -> 'record' ->> 'id' = $1::bigint::text",
            &[&task],
        )
        .expect("the cancel")
        .get(0)
}

/// Batch 11 (design-halt-per-objective.md), on the store: three gate
/// rejections in a row, all objective 19's task, halt nothing. The pass
/// yields 19 (worker stopped, `task.cancelled` with `yielded` and
/// `rejections` 3, the reason saying why) and gives the slot to 21; the
/// yield ends the run. 21's rejections then start a run of their own,
/// and a `stale` verdict between two of them neither counts nor names
/// another objective: the run is 2, still 21's.
#[test]
fn three_rejections_of_one_objective_yield_it_and_halt_nothing() {
    let base = std::env::temp_dir().join(format!("spawn-db-halt-obj-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let db = Db::new("halt_per_objective");
    let mission = backlog_mission(&db, &base, "rh", &[19, 21], 1, None);
    let none = std::collections::BTreeSet::new();
    let pass = || {
        crate::objectives::assign_next(&db.store, None, &snapshot(&db, mission), &none)
            .expect("a pass")
    };
    pass();
    let t19 = objective_task(&db, mission, 19).id;
    sent_back(&db, t19, "rejected", 0, 2);
    assert_eq!(rejection_run(&db, mission), (2, Some(19)));
    sent_back(&db, t19, "rejected", 2, 1);
    assert_eq!(rejection_run(&db, mission), (3, Some(19)));
    assert_eq!(
        super::halt_reason(&snapshot(&db, mission), 0),
        None,
        "one objective's rejections: no halt"
    );
    assert_eq!(pass().len(), 1, "21 takes the slot");
    assert_eq!(task_state(&db, mission, t19), "cancelled");
    yields_recorded(&db, &[t19]);
    let cancel = cancel_record(&db, t19);
    assert_eq!(cancel["rejections"], 3, "{cancel}");
    assert_eq!(cancel["yielded"], true);
    assert_eq!(
        cancel["reason"].as_str(),
        Some(
            format!(
                "3 gate rejections in a row, all objective 19's tasks: task #{t19} yields \
                     its slot to the next objective instead of halting the mission, its work \
                     set aside"
            )
            .as_str()
        )
    );
    assert_eq!(
        rejection_run(&db, mission),
        (0, None),
        "the yield ends the run"
    );
    assert_eq!(db.mission(mission)["halted"], Value::Null);
    let t21 = objective_task(&db, mission, 21).id;
    sent_back(&db, t21, "rejected", 0, 1);
    assert_eq!(
        rejection_run(&db, mission),
        (1, Some(21)),
        "a run of its own"
    );
    db.store.task_delivered(t21, 2).expect("delivered");
    assert!(db.store.task_reported(t21, "again").expect("reported"));
    db.record(&json!({"type": "task.gated", "id": t21, "revision": 1,
                      "verdict": "stale", "reason": "behind"}));
    assert_eq!(
        rejection_run(&db, mission),
        (1, Some(21)),
        "stale: counted nowhere"
    );
    db.record(&json!({"type": "task.gated", "id": t21, "revision": 1,
                      "verdict": "rejected", "base": "b", "note": "a check failed"}));
    assert_eq!(rejection_run(&db, mission), (2, Some(21)));
    assert_eq!(super::halt_reason(&snapshot(&db, mission), 0), None);
    let _ = std::fs::remove_dir_all(&base);
}

/// The task as the integrator reads it.
fn ready_task(db: &Db, task: i64) -> super::Task {
    let missions: Vec<super::Mission> =
        serde_json::from_value(db.store.gated_missions().expect("gated")).expect("missions");
    missions
        .into_iter()
        .flat_map(|mission| mission.tasks)
        .find(|row| row.id == task)
        .expect("the task")
}

fn verdicts(db: &Db, task: i64) -> Vec<String> {
    db.admin()
        .query(
            "select kind -> 'detail' -> 'record' ->> 'verdict' from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
                    and kind -> 'detail' -> 'record' ->> 'id' = $1
                  order by session_seq",
            &[&task.to_string()],
        )
        .expect("verdicts")
        .iter()
        .map(|row| row.get(0))
        .collect()
}

/// The common `judged_or_aborted` arguments for one task on `main`: the
/// default host-fault cap, no extra scenarios and empty scenario names.
/// The `judging` closure stays at the call site (its panics/errors are
/// the scenario under test).
fn judge_aborted<F>(
    db: &Db,
    task: i64,
    main: &str,
    mission: i64,
    silent: &super::SilentRepeatTracker,
    backoff: std::time::Duration,
    judging: F,
) where
    F: FnOnce() -> Result<bool, String>,
{
    super::judged_or_aborted(
        &db.store,
        &ready_task(db, task),
        main,
        mission,
        silent,
        backoff,
        super::HOST_FAULT_CAP,
        0,
        &[],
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
    let backoff = std::time::Duration::from_mins(5);
    judge_aborted(&db, task, &main, mission, &silent, backoff, || {
        Err("fetch the pushed branch: no such repository".to_string())
    });
    assert!(verdicts(&db, task).is_empty(), "an error is no verdict");
    judge_aborted(&db, task, &main, mission, &silent, backoff, || {
        panic!("a bug in the judging")
    });
    judge_aborted(&db, task, &main, mission, &silent, backoff, || {
        panic!("another bug, {}", "formatted")
    });
    assert_eq!(verdicts(&db, task), vec!["aborted", "aborted"]);
    let reasons: Vec<String> = db
        .admin()
        .query(
            "select kind -> 'detail' -> 'record' ->> 'reason' from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'verdict' = 'aborted'
                  order by session_seq",
            &[],
        )
        .expect("reasons")
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(reasons[0].contains("a bug in the judging"), "{reasons:?}");
    assert!(reasons[1].contains("another bug, formatted"), "{reasons:?}");
    // One that recorded its verdict, then failed: no abort on top.
    let judged = ready_task(&db, task);
    super::judged_or_aborted(
        &db.store,
        &judged,
        &main,
        mission,
        &silent,
        backoff,
        super::HOST_FAULT_CAP,
        0,
        &[],
        || {
            db.record(&json!({"type": "task.gated", "id": task, "revision": 0,
                          "verdict": "stale", "reason": "behind"}));
            db.record(&json!({"type": "task.gated", "id": task, "revision": 0,
                          "verdict": "rejected", "base": main, "note": "no"}));
            Err("then the landing failed".to_string())
        },
    );
    assert_eq!(
        verdicts(&db, task),
        vec!["aborted", "aborted", "stale", "rejected"]
    );
    // The rejection reset the count: three aborts in a row from here
    // halt the mission.
    let other = db.reported_task(mission, "x");
    for _ in 0..3 {
        judge_aborted(&db, other, &main, mission, &silent, backoff, || {
            panic!("again")
        });
    }
    assert_eq!(verdicts(&db, other), vec!["aborted"; 3]);
    integrator.pass_on(&db.store).expect("a pass");
    let halted = db.mission(mission)["halted"].clone();
    assert_str_contains(&halted, "gate aborts in a row", "halted: {halted}");
    let _ = std::fs::remove_dir_all(&base);
}

fn gated(db: &Db, mission: i64) -> super::Mission {
    let missions: Vec<super::Mission> =
        serde_json::from_value(db.store.gated_missions().expect("gated")).expect("missions");
    missions
        .into_iter()
        .find(|found| found.id == mission)
        .expect("the mission")
}

/// The fleet view's gate room (`fleet_health`) shows `mission`'s run of
/// `no_room` as the mission row folds it.
fn assert_gate_room_shown(db: &Db, mission: i64) {
    let health = db.store.fleet_health().expect("health");
    assert!(
        health.get("attention").is_none(),
        "who needs a human is /api/attention's, not a count of judge flags"
    );
    let row = health["gate_room"]
        .as_array()
        .and_then(|missions| missions.iter().find(|row| row["mission"] == mission))
        .expect("the mission's gate room");
    let fold = gated(db, mission);
    assert_eq!(row["task"].as_i64(), fold.gate_room_task);
    assert_eq!(row["waits"].as_u64(), Some(u64::from(fold.gate_room_waits)));
    assert_eq!(row["escalated"].as_bool(), Some(fold.gate_room_escalated));
    assert_eq!(row["since_ms"].as_i64(), fold.gate_room_since_ms);
    assert_eq!(row["last_ms"].as_i64(), fold.gate_room_last_ms);
}

/// The dispatcher's plan over the gate-room records the store gives now,
/// for a supervisor whose digests told it `tag`.
fn gate_room_plan(db: &Db, tag: &str) -> crate::dispatch::Plan {
    let records = db.store.gate_room_escalations().expect("escalations");
    let items =
        crate::disk::gate_room_escalations(records.as_array().map_or(&[][..], Vec::as_slice));
    let supervisor: crate::dispatch::Facts = serde_json::from_value(json!({
        "session_id": "session_supervisor", "agent_id": "agent_supervisor", "told": [tag],
    }))
    .expect("facts");
    let work = crate::deliver::Work::default();
    crate::dispatch::decide_with(&[supervisor], &work, &items, false, 0, "spawn")
}

/// Task 40: the fold. `no_room` keeps the task where it was, names the
/// free space, moves neither the abort nor the rejection count, and
/// folds the mission's run of them; a gate that judged ends the run, and
/// a real abort still counts. The fleet view's health carries the run,
/// and a told escalation stays told and unresolved while the run goes on.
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
    db.record(&json!({"type": "task.gated", "id": task, "revision": 0,
                      "verdict": "aborted", "reason": "a gate that died"}));
    for _ in 0..4 {
        db.record(&no_room(false));
    }
    db.record(&no_room(true));
    let after = gated(&db, mission);
    assert_eq!(after.gate_aborts, 1, "no_room moves no abort count");
    assert_eq!(after.gate_rejections, 0);
    assert_eq!(after.gate_room_waits, 5);
    assert!(after.gate_room_escalated);
    assert!(after.gate_room_since_ms.is_some() && after.gate_room_last_ms.is_some());
    assert_eq!(
        after.tasks[0].state,
        spawn_core::mission::TaskState::Reported
    );
    assert!(after.halted.is_none());
    assert_eq!(after.gate_room_task, Some(task));
    assert_gate_room_shown(&db, mission);
    let escalations = db.store.gate_room_escalations().expect("escalations");
    assert_eq!(
        escalations.as_array().map(Vec::len),
        Some(1),
        "{escalations}"
    );
    assert_eq!(escalations[0]["mission"], mission);
    assert_eq!(escalations[0]["free_kb"], 1024);
    // Told is a record: a digest that reached the supervisor with the
    // item's tag, however long ago. Until then it stays, whatever its age.
    let tag = format!("host gate-room-{}", escalations[0]["event_id"]);
    let digest = |key: &str, succeeded: bool| {
        db.admin()
            .execute(
                "insert into spawn_commands (principal, idempotency_key, agent_id, session_id,
                                                 action, state, succeeded, created_at_ms)
                     values ('spawn-dispatch', $1, 'agent_supervisor', 'session_supervisor',
                             jsonb_build_object('type', 'input', 'text', 'digest',
                                                'tags', jsonb_build_array($2::text)),
                             'finished', $3, 0)",
                &[&key, &tag, &succeeded],
            )
            .expect("a digest");
    };
    digest("dispatch-digest-failed", false);
    assert_eq!(
        db.store
            .gate_room_escalations()
            .expect("escalations")
            .as_array()
            .map(Vec::len),
        Some(1),
        "a digest that failed told nothing"
    );
    digest("dispatch-digest-told", true);
    // Told once, by its record: the dispatcher's told set has its tag,
    // so it is never pending again. Its run goes on, so the plan holds
    // it as told and unresolved.
    let plan = gate_room_plan(&db, &tag);
    assert!(plan.pending.is_empty(), "told once: {:?}", plan.pending);
    let told: Vec<String> = plan
        .told
        .iter()
        .map(crate::dispatch::Escalation::tag)
        .collect();
    assert_eq!(told, [tag.as_str()], "told, and the gate still has no room");
    // A no_room that names no free space or TMPDIR is refused.
    assert!(
        db.store
            .integrator_record(&json!({"type": "task.gated", "id": task, "revision": 0,
                                       "verdict": "no_room", "reason": "?"}))
            .is_err()
    );
    // Two more real aborts make three in a row: the halt still fires.
    for _ in 0..2 {
        db.record(&json!({"type": "task.gated", "id": task, "revision": 0,
                          "verdict": "aborted", "reason": "bind dir missing"}));
    }
    let after = gated(&db, mission);
    assert_eq!(after.gate_aborts, 3);
    assert_eq!(after.gate_room_waits, 0, "a gate that ran ends the run");
    assert!(after.gate_room_since_ms.is_none() && !after.gate_room_escalated);
    let plan = gate_room_plan(&db, &tag);
    assert!(
        plan.told.is_empty() && plan.pending.is_empty(),
        "told, and its run is over: resolved"
    );
    assert_gate_room_shown(&db, mission);
    assert!(super::halt_reason(&after, 0).is_some_and(|reason| reason.contains("aborts")));
    let _ = std::fs::remove_dir_all(&base);
}

/// Gate v2 step 2 (6b, D5 and D4): a second integrator on the same root
/// adopts the judging the first one runs, as a restarted integrator
/// adopts what its predecessor left: it starts no gate of its own and
/// takes over the running one. Released, the gate's outcome is
/// recorded once (the store returns the first to the other reaper) and
/// lands once, and nothing of the judging is left. Skipped where no
/// systemd user manager answers.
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
    let (mission, _task, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");
    first
        .pass_on(&db.store)
        .expect("the first integrator's pass");
    wait_started(&marks, 1);
    // The other integrator's passes take the judging over and start no
    // gate of their own.
    for _ in 0..3 {
        second
            .pass_on(&db.store)
            .expect("the second integrator's pass");
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(started(&marks).len(), 1, "no second gate");
    assert_eq!(
        second.running.borrow().len(),
        1,
        "the second runs the adopted judging"
    );
    assert_eq!(
        second.running.borrow()[0].judging,
        first.running.borrow()[0].judging,
        "the same judging"
    );
    std::fs::write(marks.join("release"), "").expect("release");
    first.settle();
    second.settle();
    let after = db.mission(mission);
    assert_eq!(after["tasks"][0]["state"], "landed", "{after}");
    let records = control_records(&db, "task.gated");
    let landed = control_records(&db, "task.landed");
    assert_eq!(
        (records.len(), landed.len()),
        (1, 1),
        "{records:?} {landed:?}"
    );
    assert_eq!(records[0]["verdict"], "accepted");
    assert_eq!(
        records
            .iter()
            .filter(|record| record["verdict"] == "aborted")
            .count(),
        0,
        "the starting integrator's outcome is not duplicated as an abort"
    );
    assert_eq!(gated(&db, mission).gate_aborts, 0);
    assert_eq!(landed[0]["judging"], records[0]["judging"]);
    let judgings = base.join("host").join(super::judging::DIRECTORY);
    assert_eq!(
        std::fs::read_dir(&judgings).expect("judgings").count(),
        0,
        "nothing left"
    );
    assert_eq!(started(&marks).len(), 1, "the gate ran once");
    // The units go before the scratch their judgings are in.
    drop(units);
    cleanup_paths(&[&base, &marks]);
}

/// The task's latest `task.gated` record and its event's id and time.
fn last_verdict(db: &Db) -> (Value, i64, i64) {
    let row = db
        .admin()
        .query_one(
            "select kind -> 'detail' -> 'record', id, recorded_at_ms from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.gated'
                  order by session_seq desc limit 1",
            &[],
        )
        .expect("the verdict");
    (row.get(0), row.get(1), row.get(2))
}

/// The gate is handed the mirror, not D6. A candidate the judging built in
/// D6 (`Judge::d6_landing_candidate` records it in the ledger and CAS
/// only) is materialized in the mirror before the gate starts: without
/// that, the gate read "no commit ... in <mirror>" and the task was gated
/// aborted (#355).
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
    fetch_agent_branch(&mirror, &source, &agent);
    // What a mission's first use does: the mirror's history into D6.
    let repo = import_mirror_d6(&mirror, &integrator.judge.root, &db.store);
    let row = snapshot(&db, mission);
    integrator
        .judge
        .judge_pushed_using(
            &db.store,
            Path::new(&mirror),
            &source,
            &main,
            &row,
            0,
            &ready_task(&db, task),
            Some(&pushed),
            None,
            |_, base, head, message| {
                super::Judge::d6_landing_candidate(repo.d6_workspace(), base, head, message)
            },
        )
        .expect("the gate accepted the candidate");
    let (record, _, _) = last_verdict(&db);
    assert_eq!(record["id"], task, "{record}");
    assert_eq!(record["verdict"], "accepted", "{record}");
    let candidate = record["candidate"]
        .as_str()
        .expect("the candidate the gate judged");
    git(&[
        "--git-dir",
        &mirror,
        "cat-file",
        "-e",
        &format!("{candidate}^{{commit}}"),
    ])
    .expect("the D6 candidate is in the mirror the gate read");
    // Materializing a D6-only candidate names its work with temporary refs
    // that belong to that one run: none stays behind for a later reader to
    // take for a branch, nor a shared one an interrupted run could leave.
    let temporary = git(&[
        "--git-dir",
        &mirror,
        "for-each-ref",
        "--format=%(refname)",
        "refs/d6-stage",
        "refs/spawn/border",
    ])
    .expect("the mirror's temporary refs");
    assert!(
        temporary.trim().is_empty(),
        "materializing the candidate left temporary refs behind: {temporary}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A sandbox that never started its command is recorded with its own
/// evidence, `sandbox_never_started`, beside the gate's fact, so a
/// record names the fault without its text being read.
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
    let record = super::gate_host_fault_fields(&failure, 1, std::time::Duration::from_mins(1));
    assert_eq!(record["evidence"], crate::gate::SANDBOX_NEVER_STARTED);
    assert_eq!(record["fact"]["on"], "sandbox");
    assert_eq!(record["fact"]["tree"], "candidate");
    let reason = record["reason"].as_str().expect("a reason");
    assert!(
        reason.starts_with("host fault: the gate's sandbox never started sh build (sandbox: ")
            && reason.contains("Can't chdir"),
        "{reason}"
    );
}

/// The host-fault cap (rev-e on gate-check-flakes): one report revision
/// of a task has at most `SPAWN_GATE_HOST_FAULT_CAP` uncounted host
/// faults. With the cap at 2, a gate that reports the same host fault on
/// every run is `host_fault` twice (no count), and the third run is
/// recorded `aborted` with a reason that says why, the fault kept under
/// `host_fault`: it counts toward the abort halt, as the next one does.
#[test]
fn host_faults_past_the_cap_on_one_revision_count_as_aborts() {
    // A host fault the cap counts: check-tests.sh's failures, every one
    // a connection error to the test database (evidence `failures`).
    let gate = "echo '| == regression: check-tests.sh must still pass'\n\
                    echo '| FAILED api::tests::one: error connecting to server: Connection refused (os error 111)'\n\
                    echo '| stage gate rejected 5ms regression: check-tests.sh must still pass'\n\
                    printf '{\"verdict\":\"rejected\",\"reason\":\"regression: check-tests.sh fails on the candidate\"}\\n' >\"$SPAWN_GATE_VERDICT\"\n";
    let (base, source, scenarios, mut integrator) = world("gate-fault-cap", gate);
    integrator.judge.host = host_settings(None, std::time::Duration::from_secs(1), 2);
    let db = Db::new("gate_host_fault_cap");
    let (mission, task, agent) = reported_w(&db, &source, &scenarios);
    push_work(&base, &source, &agent, "work.txt");
    // One judging: a pass, its gate settled, after the last record's
    // due time (a host fault's backoff) has come.
    let judge_once = |due: Option<i64>| {
        wait_until_due(due);
        integrator.pass_settle(&db.store).expect("a pass");
        last_verdict(&db).0
    };
    let first = judge_once(None);
    assert_eq!(first["verdict"], "host_fault", "{first}");
    let second = judge_once(first["due_ms"].as_i64());
    assert_eq!(second["verdict"], "host_fault", "the cap is 2: {second}");
    assert_eq!(gated(&db, mission).gate_aborts, 0, "no count yet");
    let third = judge_once(second["due_ms"].as_i64());
    assert_eq!(third["verdict"], "aborted", "past the cap: {third}");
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
    assert_eq!(third["host_fault"]["evidence"], "failures", "{third}");
    assert_eq!(
        third["host_fault"]["failures"][0]["test"],
        "api::tests::one"
    );
    assert!(third["log"].is_string(), "{third}");
    let after = gated(&db, mission);
    assert_eq!(
        (after.gate_aborts, after.gate_host_faults),
        (1, 0),
        "an abort, which ends the run of host faults"
    );
    assert_eq!(
        after.tasks[0].state,
        spawn_core::mission::TaskState::Reported
    );
    // The same revision's next host fault counts too.
    db.admin()
        .execute(
            "update mission_missions set gate_abort_due_ms = null where id = $1",
            &[&mission],
        )
        .expect("clear abort backoff before fourth gate");
    let fourth = judge_once(None);
    assert_eq!(fourth["verdict"], "aborted", "{fourth}");
    assert_eq!(gated(&db, mission).gate_aborts, 2);
    assert_eq!(
        db.store
            .task_host_faults(task, 0, &source_main(&source))
            .expect("count"),
        2
    );
    assert_eq!(super::host_fault_cap(None), 3);
    assert_eq!(super::host_fault_cap(Some(" 5 ")), 5);
    assert_eq!(super::host_fault_cap(Some("0")), 3);
    assert_eq!(super::host_fault_cap(Some("x")), 3);
    let _ = std::fs::remove_dir_all(&base);
}

/// A gate that notes its candidate in `<marks>/started`, holds until
/// `<marks>/release` exists, then writes `verdict` and exits `exit`:
/// main moves while it holds.
fn gate_holding_then(marks: &Path, lines: &str, verdict: &str, exit: i32) -> String {
    let marks = marks.to_string_lossy();
    format!(
        "echo \"$3\" >>'{marks}/started'\n\
             while [ ! -e '{marks}/release' ]; do sleep 0.05; done\n\
             {lines}\
             printf '%s\\n' '{verdict}' >\"$SPAWN_GATE_VERDICT\"\n\
             exit {exit}\n"
    )
}

/// The owner's commit with `files` (paths under the tree, directories
/// made), put in the source at its owner's ref, no branch moved.
fn owner_commit_files(base: &Path, source: &str, files: &[(&str, &str)], subject: &str) -> String {
    let clone = base.join(format!("owner-files-{}", subject.len()));
    let clone_path = clone.to_string_lossy().to_string();
    let _ = std::fs::remove_dir_all(&clone);
    git(&["clone", "-q", source, &clone_path]).expect("the owner's clone");
    for (file, text) in files {
        let path = clone.join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
        std::fs::write(path, text).expect("write");
    }
    super::tests::commit_in(&clone_path, subject);
    let commit = git(&["-C", &clone_path, "rev-parse", "HEAD"]).expect("the commit");
    let reference = super::owner::owner_ref(&commit);
    git(&[
        "-C",
        &clone_path,
        "push",
        "-q",
        "origin",
        &format!("{commit}:{reference}"),
    ])
    .expect("into the source, no branch");
    commit
}

/// A gated owner's request, as `spawn mission push --gated` records it.
fn gated_request(db: &Db, source: &str, commit: &str, reason: &str) -> i64 {
    db.store
        .source_push_request(
            source,
            commit,
            &super::owner::owner_ref(commit),
            &spawn_postgres::PushRequest {
                gated: true,
                reason: Some(reason.to_string()),
                ..spawn_postgres::PushRequest::default()
            },
        )
        .expect("the owner's gated request")
}

/// A gated owner's push (design-owner-push-between-gates.md) is a
/// judging of its source: requested while a task's gate runs, it starts
/// only after that gate, and ahead of the source's next ready task. Its
/// gate judges the owner's landing merge on the task's landing, with
/// the candidate's own scenarios and an empty protected list (D3), and
/// its acceptance moves main to that merge, `source.moved` naming the
/// verdict. The next task is judged on the new main after it.
#[test]
#[allow(clippy::too_many_lines)]
fn a_gated_owner_push_is_judged_after_the_running_gate_and_before_the_next_task() {
    let marks = fresh_marks("spawn-owner-gated");
    let release = Release(marks.clone());
    let seen = marks.to_string_lossy().to_string();
    let gate = gate_holding_then(
        &marks,
        &format!(
            "echo \"$4\" >>'{seen}/scenarios-given'\n\
                 cat \"$4/protected\" >>'{seen}/protected-seen'\n"
        ),
        "{\"verdict\":\"accepted\"}",
        0,
    );
    let (base, source, scenarios, integrator) = world("owner-gated", &gate);
    let db = Db::new("owner_gated");
    let m0 = source_main(&source);
    let (mission, _, _agent) = seed_work(&db, &base, &source, &scenarios);
    let _ = std::fs::remove_file(marks.join("release"));
    integrator.pass_on(&db.store).expect("a pass");
    assert_eq!(wait_started(&marks, 1).len(), 1, "the task's gate started");
    let commit = owner_commit_files(
        &base,
        &source,
        &[
            ("scenarios/protected", "scenarios/\n"),
            ("scenarios/check-contract.sh", "exit 0\n"),
            ("CONTRACT.md", "v1\n"),
        ],
        "owner: the contract",
    );
    let request = gated_request(&db, &source, &commit, "the contract, v1");
    let second = db.reported_task(mission, "w2");
    let second_agent = agent_of(&db, mission, second);
    push_work(&base, &source, &second_agent, "second.txt");
    pass_on_ok(&integrator, &db, "a pass while the gate runs");
    assert_eq!(
        source_main(&source),
        m0,
        "nothing moves under the task's gate"
    );
    assert_eq!(
        started(&marks).len(),
        1,
        "no other judging of the source starts"
    );
    std::fs::write(marks.join("release"), "").expect("release");
    integrator.settle();
    let landed = control_records(&db, "task.landed");
    assert_eq!(landed.len(), 1, "{landed:?}");
    let landing = landed[0]["to"].as_str().expect("the landing").to_string();
    pass_on_ok(&integrator, &db, "the pass after the gate");
    assert_eq!(
        integrator
            .running
            .borrow()
            .iter()
            .map(|gate| gate.owner)
            .collect::<Vec<_>>(),
        vec![Some(request)],
        "the owner's judging takes the source, not the second task's"
    );
    integrator.settle();
    let judged = started(&marks);
    assert_eq!(judged.len(), 2, "{judged:?}");
    let moved = control_records(&db, "source.moved");
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0]["request"], json!(request));
    assert_eq!(moved[0]["from"], landing.as_str());
    assert_eq!(moved[0]["verdict"], "accepted");
    let now = source_main(&source);
    assert_eq!(moved[0]["to"], now.as_str());
    assert_eq!(judged[1], now, "the owner's gate judged what landed");
    assert_eq!(
        git(&["--git-dir", &source, "rev-parse", &format!("{now}^1")]).expect("first parent"),
        landing,
        "the owner's landing merge is on the task's landing"
    );
    assert_eq!(
        git(&["--git-dir", &source, "rev-parse", &format!("{now}^2")]).expect("second parent"),
        commit
    );
    let given = std::fs::read_to_string(marks.join("scenarios-given")).expect("given");
    let given: Vec<&str> = given.lines().collect();
    assert_eq!(given.len(), 2, "{given:?}");
    assert_ne!(
        given[1],
        scenarios.to_string_lossy(),
        "the candidate's own scenarios"
    );
    assert!(Path::new(given[1]).ends_with("scenarios"), "{given:?}");
    assert_eq!(
        std::fs::read_to_string(marks.join("protected-seen")).expect("protected"),
        "",
        "the copy's protected list is empty"
    );
    assert!(
        !Path::new(given[1]).exists(),
        "the candidate's tree is removed after its gate"
    );
    assert!(verdicts(&db, second).is_empty(), "the second task waited");
    integrator.pass_settle(&db.store).expect("the next pass");
    assert_eq!(verdicts(&db, second), vec!["accepted"]);
    assert_eq!(started(&marks)[2].len(), 40);
    assert_eq!(
        git(&[
            "--git-dir",
            &source,
            "rev-parse",
            &format!("{}^1", source_main(&source))
        ])
        .expect("first parent"),
        now,
        "the second task landed on the owner's landing"
    );
    drop(release);
    cleanup_paths(&[&base, &marks]);
}

/// A JSON string field contains `needle`, with the caller's message.
fn assert_str_contains(value: &Value, needle: &str, message: &str) {
    assert!(
        value.as_str().is_some_and(|text| text.contains(needle)),
        "{message}"
    );
}

/// One non-settling pass whose result must be `Ok`, with the caller's
/// expect message, preserving the exact `pass_on(...).expect(..)` call.
fn pass_on_ok(integrator: &Integrator, db: &Db, message: &str) {
    integrator.pass_on(&db.store).expect(message);
}

fn task_state(db: &Db, mission: i64, task: i64) -> String {
    db.mission(mission)["tasks"]
        .as_array()
        .expect("tasks")
        .iter()
        .find(|row| row["id"] == task)
        .and_then(|row| row["state"].as_str())
        .expect("the task's state")
        .to_string()
}

/// The control records of `kind`, oldest first.
fn control_records(db: &Db, kind: &str) -> Vec<Value> {
    db.admin()
        .query(
            "select kind -> 'detail' -> 'record' from spawn_events
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = $1
                  order by session_seq",
            &[&kind],
        )
        .expect("records")
        .iter()
        .map(|row| row.get(0))
        .collect()
}
