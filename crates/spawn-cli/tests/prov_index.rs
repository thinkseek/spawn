//! Real-Git + real-PG16 integration tests for `spawn prov index`, `who`, `show`,
//! `blast`, `revert`/`split`/`compose --plan`, `spawn_commit_map_load`, and SIGKILL resume.

#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_cas::{Manifest, Store, sha256_of};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

const SOURCE: &str = "/srv/prov-test.git";
const TREE_FIXTURE_SHA256: &str =
    "191e8f57890fd35474a61e33b8876130b98c63388e00d05e7b4a36f4eb4e4707";
const CODE: &str = "0123456789abcdef0123456789abcdef01234567";

struct Scratch(PathBuf);
impl Scratch {
    fn new(case: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut base = std::env::temp_dir();
        if base.ancestors().any(|a| a.join(".transcripts").exists()) {
            base = PathBuf::from("/tmp");
        }
        let p = base.join(format!(
            "spawn-prov-{case}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn cas(&self) -> String {
        self.join("cas").display().to_string()
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn schema_url(s: &str) -> String {
    let url = std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL");
    format!(
        "{url}{}options=-csearch_path%3D{s}",
        if url.contains('?') { '&' } else { '?' }
    )
}

struct Work {
    dir: PathBuf,
    clock: i64,
}
impl Work {
    fn init(root: &Path) -> Self {
        let dir = root.join("work");
        std::fs::create_dir_all(&dir).unwrap();
        let w = Self {
            dir,
            clock: 1_700_000_000,
        };
        w.git(&["init", "-q", "-b", "main"]);
        w
    }
    fn git_dir(&self) -> String {
        self.dir.join(".git").display().to_string()
    }
    fn git(&self, args: &[&str]) -> String {
        let out = spawn_host::test_git_command()
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .env("GIT_AUTHOR_DATE", format!("{} +0000", self.clock))
            .env("GIT_COMMITTER_DATE", format!("{} +0000", self.clock))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
    fn write(&self, path: &str, text: &str) {
        let f = self.dir.join(path);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, text).unwrap();
    }
    fn commit(&mut self, msg: &str) -> String {
        self.clock += 1;
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", msg]);
        self.git(&["rev-parse", "HEAD"])
    }
    fn merge(&mut self, br: &str, msg: &str) -> String {
        self.clock += 1;
        self.git(&["merge", "-q", "--no-ff", "-m", msg, br]);
        self.git(&["rev-parse", "HEAD"])
    }
    fn task(&mut self, task: i64, agent: &str, body: &str, f: impl FnOnce(&Self)) {
        self.git(&["checkout", "-q", "-b", &format!("spawn/{agent}"), "main"]);
        f(self);
        let head = self.commit(&format!("spawn checkpoint exec_{task}"));
        self.git(&["checkout", "-q", "main"]);
        self.merge(
            &format!("spawn/{agent}"),
            &format!("Task {task}\n\n{body}\n\nSpawn-Task: {task}\nSpawn-Head: {head}\n"),
        );
    }
}

fn spawn_env(schema: &str, args: &[&str], env: &[(&str, &Path)]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_spawn"));
    c.args(args)
        .env("SPAWN_DATABASE_URL", schema_url(schema))
        .env_remove("SPAWN_WORKSPACE_ROOT")
        .env_remove("SPAWN_DATA_ROOT");
    for (k, v) in env {
        c.env(k, v);
    }
    c
}

fn spawn(schema: &str, args: &[&str]) -> Output {
    spawn_env(schema, args, &[]).output().unwrap()
}

fn spawn_json(schema: &str, args: &[&str]) -> Value {
    let out = spawn(schema, args);
    assert!(
        out.status.success(),
        "spawn {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn canonical(c: &mut Client) -> BTreeMap<String, Value> {
    let names: HashMap<i64, String> = c
        .query("select id, change_id || '#' || rev from prov_changes", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    c.query(
        "select change_id || '#' || rev, spawn_prov_canonical(id) from prov_changes",
        &[],
    )
    .unwrap()
    .iter()
    .map(|r| {
        let mut v: Value = r.get(1);
        for e in v["entries"].as_array_mut().into_iter().flatten() {
            if let Some(o) = e["origin"].as_i64() {
                e["origin"] = json!(names[&o]);
            }
        }
        (r.get(0), v)
    })
    .collect()
}

fn count(c: &mut Client, table: &str) -> i64 {
    c.query_one(&format!("select count(*) from {table}"), &[])
        .unwrap()
        .get(0)
}

struct IndexFixture {
    work: Work,
    import: String,
    a1: String,
    a2: String,
    landing: String,
    b1: String,
}

fn seed_index_fixture(schema: &TestSchema, scratch: &Scratch) -> (IndexFixture, Client) {
    let mut work = Work::init(&scratch.0);
    work.write("README.md", "the project\n");
    work.write("Cargo.lock", "# locked\n");
    work.write("tool.sh", "echo tool\n");
    let import = work.commit("Initial import");
    work.git(&["checkout", "-q", "-b", "spawn/agent_a"]);
    work.write("src/a.rs", "one\ntwo\nthree\n");
    let a1 = work.commit("spawn checkpoint exec_a1");
    work.write("src/a.rs", "one\nTWO\nthree\n");
    let a2 = work.commit("spawn checkpoint exec_a2");
    work.git(&["checkout", "-q", "main"]);
    work.write("docs/owner.md", "owner\n");
    let _owner = work.commit("An owner's fix");
    work.git(&["checkout", "-q", "spawn/agent_a"]);
    work.merge("main", "spawn: merge main into agent_a");
    work.write("src/a.rs", "one\nTWO\nthree\nfour\n");
    let mut mode = std::fs::metadata(work.dir.join("tool.sh"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o755);
    std::fs::set_permissions(work.dir.join("tool.sh"), mode).unwrap();
    let a3 = work.commit("spawn checkpoint exec_a3");
    work.git(&["checkout", "-q", "main"]);
    let landing = work.merge("spawn/agent_a", &format!("Add a.rs (task 11)\n\nWhat changed\n    Spawn-Task: 99\n\nSpawn-Task: 11\nSpawn-Head: {a3}\n"));
    work.git(&["checkout", "-q", "-b", "spawn/agent_b"]);
    work.write("src/b.rs", "bee\n");
    let b1 = work.commit("spawn checkpoint exec_b1");
    work.git(&["checkout", "-q", "main"]);

    let mut client = Client::connect(&schema_url(schema), NoTls).unwrap();
    client.batch_execute(
        "insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms) overriding system value values (1, 'prov', 'human', 0, 0);
         insert into grading_presets (preset_id, engine_label, model_label, model_profile, cost_rank, window_start_ms, created_at_ms, updated_at_ms, last_event)
         values ('opus', 'claude', 'claude-opus-5-5', 'default', 1, 0, 0, 0, 0);
         insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms, preset_id)
         overriding system value values (11, 1, 'ephemeral', 'agent_a', 'session_a', 'a', 'human', 1000, 1000, 'opus'),
                                        (12, 1, 'ephemeral', 'agent_b', 'session_b', 'b', 'human', 1000, 1000, null);"
    ).unwrap();
    for (seq, ex) in ["exec_a1", "exec_a2", "exec_a3"].into_iter().enumerate() {
        let seq_i64 = i64::try_from(seq).unwrap() + 1;
        client.execute("insert into spawn_events (agent_id, session_id, execution_id, source, kind, session_seq, recorded_at_ms) values ('agent_a', 'session_a', $1, 'bridge', $2, $3, 1000)", &[&ex, &json!({"name": "execution.started", "detail": {}}), &seq_i64]).unwrap();
    }
    (
        IndexFixture {
            work,
            import,
            a1,
            a2,
            landing,
            b1,
        },
        client,
    )
}

fn verify_who_and_reader(schema: &TestSchema, fx: &IndexFixture, git_dir: &str) {
    let line = spawn_json(
        schema,
        &[
            "prov",
            "who",
            "src/a.rs:2",
            "--source",
            SOURCE,
            "--repo",
            git_dir,
        ],
    );
    assert_eq!(
        (&line["commit"], &line["execution_id"]),
        (&json!(fx.a2), &json!("exec_a2"))
    );
    let file = spawn_json(
        schema,
        &[
            "prov", "who", "src/a.rs", "--source", SOURCE, "--repo", git_dir,
        ],
    );
    assert_eq!(
        (&file["commit"], &file["origin"]["rev"]),
        (&json!(fx.landing), &json!(3))
    );

    let reader = PostgresStore::connect_with_options(
        &spawn_postgres::role_url_with_passfile(&schema_url(schema), "spawn_reader", None).unwrap(),
        &spawn_postgres::ConnectOptions::default(),
    )
    .unwrap();
    assert_eq!(
        reader
            .prov_path_history(&format!("git:{SOURCE}"), "src/a.rs", Some("src"))
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        reader
            .prov_changes_for_result(&format!("git1:{}", fx.landing))
            .unwrap()
            .len(),
        1
    );
}

fn verify_who_reader_and_plans(schema: &TestSchema, fx: &IndexFixture, git_dir: &str) {
    verify_who_and_reader(schema, fx, git_dir);
    let refs = fx.work.git(&["for-each-ref"]);
    assert_eq!(
        spawn_json(schema, &["prov", "blast", "11"])["changes"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        spawn_json(
            schema,
            &[
                "prov", "revert", "--plan", "11", "--source", SOURCE, "--repo", git_dir
            ]
        )["result"],
        fx.landing
    );
    assert_eq!(
        spawn_json(
            schema,
            &[
                "prov", "split", "--plan", "11", "--paths", "src", "--source", SOURCE, "--repo",
                git_dir
            ]
        )["parts"][0]["paths"],
        json!(["src/a.rs"])
    );
    let sub_refused = spawn(
        schema,
        &[
            "prov",
            "split",
            "--plan",
            "11",
            "--paths",
            "src/a.rs:2",
            "--source",
            SOURCE,
            "--repo",
            git_dir,
        ],
    );
    assert_eq!(
        (
            sub_refused.status.code(),
            &serde_json::from_slice::<Value>(&sub_refused.stdout).unwrap()["granularity"]
        ),
        (Some(1), &json!("file"))
    );
    assert_eq!(
        spawn_json(
            schema,
            &[
                "prov", "compose", "--plan", &fx.a1, "--source", SOURCE, "--repo", git_dir
            ]
        )["plan"],
        "compose"
    );
    assert!(
        !spawn(
            schema,
            &[
                "prov", "revert", "11", "--source", SOURCE, "--repo", git_dir
            ]
        )
        .status
        .success()
    );
    assert_eq!(fx.work.git(&["for-each-ref"]), refs);
}

#[test]
fn index_show_who_blast_plans_and_reader_login_e2e() {
    let schema = TestSchema::new("prov_index");
    let _store = schema.store();
    let scratch = Scratch::new("index");
    let (fx, mut client) = seed_index_fixture(&schema, &scratch);

    let git_dir = fx.work.git_dir();
    let first = spawn_json(
        &schema,
        &["prov", "index", "--source", SOURCE, "--repo", &git_dir],
    );
    assert_eq!(
        (&first["edit"], &first["land"], &first["import"]),
        (&json!(4), &json!(1), &json!(2))
    );

    let task_ch = spawn_json(&schema, &["prov", "show", "11"])["changes"]
        .as_array()
        .unwrap()
        .clone();
    let edits: Vec<_> = task_ch
        .iter()
        .filter(|c| c["change"]["kind"] == "edit")
        .collect();
    let land = task_ch
        .iter()
        .find(|c| c["change"]["kind"] == "land")
        .unwrap();
    assert_eq!(
        (
            edits.len(),
            &edits[2]["change"]["preset_id"],
            &land["change"]["result"]
        ),
        (3, &json!("opus"), &json!(format!("git1:{}", fx.landing)))
    );
    assert_eq!(
        edits[2]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "tool.sh")
            .unwrap()["class"],
        "mechanical"
    );
    assert_eq!(
        spawn_json(&schema, &["prov", "show", &fx.import])["changes"][0]["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "Cargo.lock")
            .unwrap()["class"],
        "generated"
    );
    assert_eq!(
        spawn_json(&schema, &["prov", "show", &fx.b1])["changes"][0]["change"]["attributed"],
        "inferred"
    );
    assert_eq!(
        client
            .query_one(
                "select count(*) from prov_entries where before = after and class <> 'mechanical'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        0
    );

    let before = canonical(&mut client);
    assert_eq!(
        spawn_json(
            &schema,
            &["prov", "index", "--source", SOURCE, "--repo", &git_dir]
        )["recorded"],
        0
    );
    assert_eq!(canonical(&mut client), before);
    verify_who_reader_and_plans(&schema, &fx, &git_dir);
}

#[test]
fn commit_map_rename_shows_old_and_new_oids() {
    let schema = TestSchema::new("prov_commit_map");
    let _store = schema.store();
    let scratch = Scratch::new("map");
    let mut work = Work::init(&scratch.0);
    work.write("README.md", "x\n");
    let new = work.commit("Imported after rewrite");
    let old = "ab".repeat(20);
    let mut client = Client::connect(&schema_url(&schema), NoTls).unwrap();
    let rec_id: i64 = client.query_one("select spawn_prov_record_change($1, '[]'::jsonb, null)", &[&json!({"change_id": "cbeforetherewriteaaaaaaaaaa", "rev": 1, "kind": "import", "domain": format!("git:{SOURCE}"), "agent_id": "imported", "attributed": "imported", "base": "git1:0000", "result": format!("git1:{old}"), "boundary": "backfill", "at_ms": 1})]).unwrap().get(0);
    client
        .query_one("select spawn_commit_map_load($1)", &[&json!([[old, new]])])
        .unwrap();
    assert_eq!(
        spawn_json(
            &schema,
            &[
                "prov",
                "index",
                "--source",
                SOURCE,
                "--repo",
                &work.git_dir()
            ]
        )["recorded"],
        0
    );
    for id in [&old, &new] {
        assert_eq!(
            spawn_json(&schema, &["prov", "show", id])["changes"][0]["change"]["id"],
            rec_id
        );
    }
}

#[test]
fn sigkill_resume_matches_uninterrupted_index_run() {
    let sc = Scratch::new("killed");
    let mut work = Work::init(&sc.0);
    let (whole, killed) = (
        TestSchema::new("prov_whole"),
        TestSchema::new("prov_killed"),
    );
    let (_ws, _ks) = (whole.store(), killed.store());
    let (mut wc, mut kc) = (
        Client::connect(&schema_url(&whole), NoTls).unwrap(),
        Client::connect(&schema_url(&killed), NoTls).unwrap(),
    );
    for c in [&mut wc, &mut kc] {
        c.batch_execute("insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms) overriding system value values (1, 'prov', 'human', 0, 0);").unwrap();
    }
    work.write("README.md", "start\n");
    work.commit("init");
    for t in 1..=20_i64 {
        let ag = format!("agent_{t}");
        for c in [&mut wc, &mut kc] {
            c.execute("insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms) overriding system value values ($1, 1, 'ephemeral', $2, $2, 'b', 'human', 1000, 1000)", &[&t, &ag]).unwrap();
        }
        let br = format!("spawn/{ag}");
        work.git(&["checkout", "-q", "-b", &br]);
        for s in 1..=2 {
            work.write(&format!("src/{t}/{s}.rs"), &format!("{t} {s}\n"));
            work.commit(&format!("spawn checkpoint exec_{t}_{s}"));
        }
        let head = work.git(&["rev-parse", "HEAD"]);
        work.git(&["checkout", "-q", "main"]);
        work.merge(
            &br,
            &format!("Task {t}\n\nSpawn-Task: {t}\nSpawn-Head: {head}\n"),
        );
    }
    let git_dir = work.git_dir();
    assert_eq!(
        spawn_json(
            &whole,
            &["prov", "index", "--source", SOURCE, "--repo", &git_dir]
        )["land"],
        20
    );
    let total = count(&mut wc, "prov_changes");

    let cname = format!("prov_killed_child_{}", std::process::id());
    let curl = format!("{}&application_name={cname}", schema_url(&killed));
    let mut delay = Duration::from_millis(20);
    for _ in 0..40 {
        let mut ch = Command::new(env!("CARGO_BIN_EXE_spawn"))
            .args(["prov", "index", "--source", SOURCE, "--repo", &git_dir])
            .env("SPAWN_DATABASE_URL", &curl)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(delay);
        let _ = ch.kill();
        let _ = ch.wait();
        let dl = Instant::now() + Duration::from_mins(1);
        while kc
            .query_one(
                "select count(*) from pg_stat_activity where application_name = $1",
                &[&cname],
            )
            .unwrap()
            .get::<_, i64>(0)
            > 0
        {
            assert!(Instant::now() < dl);
            std::thread::sleep(Duration::from_millis(20));
        }
        if count(&mut kc, "prov_changes") > 0 {
            break;
        }
        delay += Duration::from_millis(20);
    }
    let partial = count(&mut kc, "prov_changes");
    let rest = spawn_json(
        &killed,
        &["prov", "index", "--source", SOURCE, "--repo", &git_dir],
    );
    assert_eq!(rest["recorded"].as_i64().unwrap() + partial, total);
    assert_eq!(canonical(&mut kc), canonical(&mut wc));
    assert_eq!(
        spawn_json(
            &killed,
            &["prov", "index", "--source", SOURCE, "--repo", &git_dir]
        )["recorded"],
        0
    );
}

fn sha256(bytes: &[u8]) -> String {
    format!(
        "sha256:{}",
        spawn_cas::sha256_reader(&mut &bytes[..]).unwrap().hex()
    )
}

fn seed_durability_fixture(schema: &TestSchema, scratch: &Scratch) -> (Work, Vec<u8>) {
    const DUR_SRC: &str = "/srv/prov-durability.git";
    let mut work = Work::init(&scratch.0);
    work.write("src/a.rs", "one\n");
    work.write("src/b.rs", "bee\n");
    work.commit("Initial import");
    work.task(11, "agent_a", "What changed: a.rs", |w| {
        w.write("src/a.rs", "one\nbroken\n");
        w.write("src/new.rs", "new\n");
    });
    work.task(12, "agent_b", "Restored a.rs", |w| {
        w.write("src/a.rs", "one\n");
        std::fs::remove_file(w.dir.join("src/new.rs")).unwrap();
    });
    work.task(13, "agent_c", "reverts: task 11\nSpawn-Task-Note", |w| {
        w.write("src/b.rs", "bee\nfixed\n");
    });
    work.task(14, "agent_d", "Tried to undo 13", |w| {
        w.write("src/b.rs", "bee\nnot quite\n");
    });

    let mut client = Client::connect(&schema_url(schema), NoTls).unwrap();
    client.batch_execute(
        "insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms) overriding system value values (1, 'prov', 'human', 0, 0);
         insert into grading_presets (preset_id, engine_label, model_label, model_profile, cost_rank, window_start_ms, created_at_ms, updated_at_ms, last_event)
         values ('opus', 'claude', 'claude-opus-5-5', 'default', 1, 0, 0, 0, 0), ('sonnet', 'claude', 'claude-sonnet-5-5', 'default', 2, 0, 0, 0, 0), ('haiku', 'claude', 'claude-haiku-5-5', 'default', 3, 0, 0, 0, 0);
         insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms, preset_id)
         overriding system value values (11,1,'ephemeral','agent_a','session_a','a','human',1000,1000,'opus'),(12,1,'ephemeral','agent_b','session_b','b','human',1000,1000,'sonnet'),(13,1,'ephemeral','agent_c','session_c','c','human',1000,1000,'sonnet'),(14,1,'ephemeral','agent_d','session_d','d','human',1000,1000,'haiku');"
    ).unwrap();
    for (seq, (task, brief)) in [
        (11, "Obj 1\n\nreverts: task 99 inline"),
        (12, "Undo 11\n\nReverts: task 11\n"),
        (
            13,
            "Fix 12\n\n- fixes: task 12\nsupersedes: task 11 (refactor)\n",
        ),
        (14, "Undo 13\n\nreverts: task 13\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let seq_i64 = i64::try_from(seq).unwrap() + 1;
        client.execute("insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) values ('spawn_supervisor', 'session_control', 'control', $1, $2, 1000)", &[&json!({"name": "control.recorded", "detail": {"record": {"type": "task.assigned", "id": task, "mission_id": 1, "brief": brief, "created_by": "spawn_supervisor"}}}), &seq_i64]).unwrap();
    }
    let root = scratch.0.join("root");
    let big = vec![9u8; 4096];
    std::fs::create_dir_all(root.join(".oversized")).unwrap();
    for (ag, p, b) in [
        ("agent_d", "data/model.bin", big.as_slice()),
        ("agent_a", "old.bin", b"old"),
    ] {
        std::fs::write(
            root.join(".oversized").join(ag),
            format!("told\0{} {}\0{p}\0", b.len(), sha256(b)),
        )
        .unwrap();
    }
    let (git_dir, root_s) = (work.git_dir(), root.display().to_string());
    assert_eq!(
        spawn_json(
            schema,
            &[
                "prov", "index", "--source", DUR_SRC, "--repo", &git_dir, "--root", &root_s
            ]
        )["land"],
        4
    );
    assert_eq!(
        spawn_json(
            schema,
            &[
                "prov", "index", "--source", DUR_SRC, "--repo", &git_dir, "--root", &root_s
            ]
        )["recorded"],
        0
    );
    (work, big)
}

#[test]
fn landings_supersede_by_the_dispatchers_brief_and_durability_charges_confirmed_defects() {
    const DUR_SRC: &str = "/srv/prov-durability.git";
    let schema = TestSchema::new("prov_durability");
    let _store = schema.store();
    let scratch = Scratch::new("brief");
    let (work, big) = seed_durability_fixture(&schema, &scratch);

    let land_of = |t: i64| {
        spawn_json(&schema, &["prov", "show", &t.to_string()])["changes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["change"]["kind"] == "land")
            .unwrap()
            .clone()
    };
    let sups = |v: &Value| {
        let mut e: Vec<(String, Value)> = v["edges"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| x["kind"] == "supersedes")
            .map(|x| (x["dst"].as_str().unwrap().into(), x["detail"].clone()))
            .collect();
        e.sort_by_key(|x| x.1.to_string());
        e
    };
    let (l11, l12, l13, l14) = (land_of(11), land_of(12), land_of(13), land_of(14));
    let (id11, id12, id13) = (
        l11["change"]["change_id"].as_str().unwrap(),
        l12["change"]["change_id"].as_str().unwrap(),
        l13["change"]["change_id"].as_str().unwrap(),
    );
    assert!(sups(&l11).is_empty());
    assert_eq!(
        sups(&l12),
        [(
            id11.into(),
            json!({"reason": "defect", "evidence": "level1_revert", "target_task": 11})
        )]
    );
    assert_eq!(
        sups(&l13),
        [
            (
                id12.into(),
                json!({"reason": "defect", "evidence": "dispatcher_fixes", "target_task": 12})
            ),
            (
                id11.into(),
                json!({"reason": "refactor", "evidence": "dispatcher_supersedes", "target_task": 11})
            )
        ]
    );
    assert_eq!(
        sups(&l14),
        [(
            id13.into(),
            json!({"reason": "defect", "evidence": "unverified_revert", "target_task": 13})
        )]
    );
    let model = l14["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "data/model.bin")
        .unwrap();
    assert_eq!(
        (&model["after"], &model["size"]),
        (&json!(sha256(&big)), &json!(4096))
    );
    assert!(
        !work
            .git(&["ls-tree", "-r", "--name-only", "main"])
            .contains("model.bin")
    );
    verify_durability_report(&schema, DUR_SRC);
}

fn verify_durability_report(schema: &TestSchema, dur_src: &str) {
    let rep = spawn_json(schema, &["prov", "durability", "--json"]);
    assert_eq!(
        (&rep["shadow"], &rep["landings"], &rep["not_scored"]),
        (
            &json!(true),
            &json!(4),
            &json!({"refactor": 1, "unverified_revert": 1})
        )
    );
    let prow = |p: &str| {
        rep["presets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["preset_id"] == p)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (
            &prow("opus")["confirmed_defects"],
            &prow("sonnet")["confirmed_defects"],
            &prow("sonnet")["fixes_reported"]
        ),
        (&json!(1), &json!(0), &json!(1))
    );
    assert_eq!(
        spawn_json(
            schema,
            &[
                "prov",
                "durability",
                "--json",
                "--source",
                dur_src,
                "--window-landings",
                "1"
            ]
        )["defects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        String::from_utf8_lossy(&spawn(schema, &["prov", "durability"]).stdout)
            .contains("shadow only")
    );
    for bad in [
        &["prov", "durability", "--window-landings", "0"][..],
        &["prov", "durability", "--window-days", "x"],
        &["prov", "durability", "--since", "1d"],
    ] {
        assert!(!spawn(schema, bad).status.success());
    }
}

fn snapshot(schema: &str, scratch: &Scratch, dir: &Path, name: &str, more: &[&str]) -> Value {
    let (d, c) = (dir.display().to_string(), scratch.cas());
    let mut args = vec!["prov", "snapshot", &d, "--ref", name, "--cas", &c];
    args.extend_from_slice(more);
    spawn_json(schema, &args)
}

fn refused(out: &Output) -> String {
    assert!(
        !out.status.success(),
        "not refused: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn write_text(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn prov_rows(c: &mut Client) -> (i64, i64, i64) {
    (
        count(c, "prov_changes"),
        count(c, "prov_entries"),
        count(c, "prov_edges"),
    )
}

fn verify_rollback_and_repair(
    schema: &str,
    client: &mut Client,
    scratch: &Scratch,
    good: &str,
    bad: &str,
) {
    let blast = spawn_json(schema, &["prov", "blast", bad]);
    let named: Vec<(&str, i64)> = blast["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["ref"].as_str().unwrap(), r["rev"].as_i64().unwrap()))
        .collect();
    assert_eq!(named, [("clean", 2), ("merge-3", 2)]);
    let code_blast = spawn_json(schema, &["prov", "blast", CODE]);
    let code_refs: BTreeSet<&str> = code_blast["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["ref"].as_str().unwrap())
        .collect();
    assert_eq!(code_refs.len(), 11);

    let before = prov_rows(client);
    let plan = spawn_json(
        schema,
        &[
            "prov",
            "rollback",
            "--plan",
            "clean",
            good,
            "--cas",
            &scratch.cas(),
        ],
    );
    assert_eq!(
        (&plan["kind"], &plan["refused"], prov_rows(client)),
        (&json!("revert"), &Value::Null, before)
    );
    assert_eq!(
        spawn_json(
            schema,
            &["prov", "rollback", "clean", good, "--cas", &scratch.cas()]
        )["recorded"],
        true
    );
    assert_eq!(
        spawn_json(
            schema,
            &["prov", "rollback", "clean", good, "--cas", &scratch.cas()]
        )["recorded"],
        false
    );
}

#[test]
fn pipeline_blast_rollback_and_repair_e2e() {
    let schema = TestSchema::new("prov_data_pipeline");
    let _store = schema.store();
    let mut client = Client::connect(&schema_url(&schema), NoTls).unwrap();
    let scratch = Scratch::new("pipeline");
    let (raw_d, clean_d, merge_d, cfg) = (
        scratch.join("data/raw"),
        scratch.join("data/clean"),
        scratch.join("data/merge"),
        scratch.join("pipeline.toml"),
    );
    write_text(&cfg, "clean = \"uppercase\"\n");
    for n in 0..100 {
        write_text(
            &raw_d.join(format!("shard-{n:03}")),
            &format!("record {n}\n"),
        );
    }
    let raw = snapshot(&schema, &scratch, &raw_d, "raw", &[]);
    assert_eq!(
        (&raw["recorded"], &raw["kind"], &raw["entries"]),
        (&json!(true), &json!("import"), &json!(100))
    );

    let clean_one = |n: usize| {
        write_text(
            &clean_d.join(format!("shard-{n:03}")),
            &std::fs::read_to_string(raw_d.join(format!("shard-{n:03}")))
                .unwrap()
                .to_uppercase(),
        );
    };
    for n in 0..100 {
        clean_one(n);
    }
    let cfg_s = cfg.display().to_string();
    let snap_clean = || {
        snapshot(
            &schema,
            &scratch,
            &clean_d,
            "clean",
            &["--input", "raw", "--code", CODE, "--config", &cfg_s],
        )
    };
    let clean = snap_clean();
    assert_eq!(
        (&clean["kind"], clean["used"].as_array().unwrap().len()),
        (&json!("derive"), 3)
    );
    let good = clean["snapshot"].as_str().unwrap().to_string();

    let merge_group = |g: usize| {
        let text: String = (g * 10..(g + 1) * 10)
            .map(|n| std::fs::read_to_string(clean_d.join(format!("shard-{n:03}"))).unwrap())
            .collect();
        write_text(&merge_d.join(format!("g{g}/merged.txt")), &text);
        let ins: Vec<String> = (g * 10..(g + 1) * 10)
            .flat_map(|n| {
                [
                    "--input".into(),
                    sha256_of(&std::fs::read(clean_d.join(format!("shard-{n:03}"))).unwrap())
                        .to_string(),
                ]
            })
            .collect();
        let mut more: Vec<&str> = ins.iter().map(String::as_str).collect();
        more.extend(["--code", CODE]);
        snapshot(
            &schema,
            &scratch,
            &merge_d.join(format!("g{g}")),
            &format!("merge-{g}"),
            &more,
        )
    };
    for g in 0..10 {
        assert_eq!(merge_group(g)["used"].as_array().unwrap().len(), 11);
    }

    write_text(&clean_d.join("shard-037"), "garbage\n");
    let corrupt = snap_clean();
    assert_eq!(
        (&corrupt["rev"], &corrupt["entries"]),
        (&json!(2), &json!(1))
    );
    let bad = corrupt["snapshot"].as_str().unwrap().to_string();
    for g in 0..10 {
        assert_eq!(merge_group(g)["recorded"], json!(g == 3));
    }
    verify_rollback_and_repair(&schema, &mut client, &scratch, &good, &bad);
    clean_one(37);
    assert_eq!(
        (&snap_clean()["recorded"], &merge_group(3)["rev"]),
        (&json!(false), &json!(3))
    );
    Store::open(scratch.join("cas"))
        .unwrap()
        .verify_snapshot(&spawn_cas::Digest::parse(&good).unwrap())
        .unwrap();
}

#[test]
fn golden_tree_and_pin_retention_matrix() {
    let schema = TestSchema::new("prov_data_golden");
    let _store = schema.store();
    let mut client = Client::connect(&schema_url(&schema), NoTls).unwrap();
    let scratch = Scratch::new("golden");

    let fx = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../spawn-node-proto/testdata/node-protocol-v1/tree");
    let tree = scratch.join("data/tree");
    for p in ["build", "check-tests.sh", "sub/001.sh"] {
        std::fs::create_dir_all(tree.join(p).parent().unwrap()).unwrap();
        std::fs::write(tree.join(p), std::fs::read(fx.join(p)).unwrap()).unwrap();
    }
    assert_eq!(
        snapshot(&schema, &scratch, &tree, "tree", &[])["snapshot"],
        format!("sha256:{TREE_FIXTURE_SHA256}")
    );
    let before = prov_rows(&mut client);
    assert_eq!(
        snapshot(&schema, &scratch, &tree, "tree", &["--input", "tree"])["recorded"],
        false
    );
    assert!(
        refused(&spawn(&schema, &["prov", "blast", TREE_FIXTURE_SHA256])).contains("unprefixed")
    );
    assert_eq!(prov_rows(&mut client), before);

    let model = scratch.join("data/model");
    write_text(&model.join("shared.bin"), "shared");
    let snaps: Vec<String> = (1..=4)
        .map(|v| {
            write_text(&model.join("weights.bin"), &format!("v{v}"));
            snapshot(&schema, &scratch, &model, "model", &[])["snapshot"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let cas = Store::open(scratch.join("cas")).unwrap();
    assert!(!cas.has(&sha256_of(b"v1")) && cas.has(&sha256_of(b"shared")));
    cas.gc(&spawn_cas::Quotas::from([(
        spawn_cas::NS_DATA.to_string(),
        0,
    )]))
    .unwrap();
    let first_d = spawn_cas::Digest::parse(&snaps[0]).unwrap();
    assert!(cas.has(&first_d) && cas.kept_manifests("model").unwrap().contains(&first_d));
    assert!(
        refused(&spawn(
            &schema,
            &[
                "prov",
                "rollback",
                "model",
                &snaps[0],
                "--cas",
                &scratch.cas()
            ]
        ))
        .contains("no longer kept")
    );
    assert_eq!(
        spawn_json(
            &schema,
            &[
                "prov",
                "rollback",
                "model",
                &snaps[1],
                "--cas",
                &scratch.cas()
            ]
        )["rev"],
        5
    );
    write_text(&model.join("weights.bin"), "v5");
    let light = snapshot(&schema, &scratch, &model, "model", &["--digest-only"])["snapshot"]
        .as_str()
        .unwrap()
        .to_string();
    write_text(&model.join("weights.bin"), "v6");
    snapshot(&schema, &scratch, &model, "model", &[]);
    assert!(
        refused(&spawn(
            &schema,
            &["prov", "rollback", "model", &light, "--cas", &scratch.cas()]
        ))
        .contains("digest-only")
    );
}

#[test]
fn over_10k_folding_security_refusals_and_sigkill_recovery() {
    let schema = TestSchema::new("prov_data_fold_sec");
    let _store = schema.store();
    let mut client = Client::connect(&schema_url(&schema), NoTls).unwrap();
    let scratch = Scratch::new("fold_sec");

    let big = scratch.join("data/big");
    for n in 0..10_001 {
        write_text(
            &big.join(format!(
                "{}/{n:05}",
                if n % 2 == 0 { "even" } else { "odd" }
            )),
            &n.to_string(),
        );
    }
    write_text(&big.join("README"), "top\n");
    let bshot = snapshot(&schema, &scratch, &big, "big", &["--digest-only"]);
    assert_eq!(
        (&bshot["entries"], &bshot["folded"]),
        (&json!(3), &json!(true))
    );
    write_text(&big.join("odd/extra"), "x");
    assert_eq!(
        snapshot(&schema, &scratch, &big, "big", &["--digest-only"])["folded"],
        false
    );
    let flat = scratch.join("data/flat");
    for n in 0..10_005 {
        write_text(&flat.join(format!("f{n:05}")), &n.to_string());
    }
    let fshot = snapshot(&schema, &scratch, &flat, "flat", &["--digest-only"]);
    assert_eq!(
        (&fshot["entries"], &fshot["folded"]),
        (&json!(1), &json!(true))
    );

    let (ws, linked, holder, selfish) = (
        scratch.join("ws"),
        scratch.join("data/linked"),
        scratch.join("data/holder"),
        scratch.join("data/selfish"),
    );
    write_text(&ws.join("agent_x/data/a"), "a");
    write_text(&holder.join(".transcripts/a/native.jsonl"), "{}\n");
    write_text(&linked.join("a"), "a");
    write_text(&scratch.join("secret/key"), "secret");
    std::os::unix::fs::symlink("../../secret/key", linked.join("key")).unwrap();
    write_text(&selfish.join("a"), "a");
    let att = |d: &Path, e: &[(&str, &Path)]| {
        refused(
            &spawn_env(
                &schema,
                &[
                    "prov",
                    "snapshot",
                    &d.display().to_string(),
                    "--ref",
                    "d",
                    "--cas",
                    &scratch.cas(),
                ],
                e,
            )
            .output()
            .unwrap(),
        )
    };
    assert!(
        att(&ws.join("agent_x/data"), &[("SPAWN_WORKSPACE_ROOT", &ws)])
            .contains("inside the workspace root")
    );
    std::fs::create_dir_all(ws.join(".transcripts/agent_x")).unwrap();
    assert!(att(&ws.join("agent_x/data"), &[]).contains("inside a workspace root"));
    assert!(att(&holder, &[]).contains("transcript directory"));
    assert!(att(&linked, &[]).contains("points outside"));
    assert!(
        att(&selfish, &[("SPAWN_DATA_ROOT", &scratch.join("other"))])
            .contains("outside SPAWN_DATA_ROOT")
    );
    assert!(
        refused(&spawn(
            &schema,
            &[
                "prov",
                "snapshot",
                &selfish.display().to_string(),
                "--ref",
                "d",
                "--cas",
                &selfish.join("cas").display().to_string()
            ]
        ))
        .contains("inside it")
    );
    verify_sigkill_recovery(&schema, &mut client, &scratch);
}

fn verify_sigkill_recovery(schema: &str, client: &mut Client, scratch: &Scratch) {
    let set = scratch.join("data/set");
    for n in 0..1000 {
        write_text(
            &set.join(format!("p-{:02}/{n:04}", n % 20)),
            &format!("row {n}\n"),
        );
    }
    let (set_s, cas_s) = (set.display().to_string(), scratch.cas());
    let sargs = ["prov", "snapshot", &set_s, "--ref", "set", "--cas", &cas_s];
    let cname = format!("prov_data_sigkill_{}", std::process::id());
    let curl = format!("{}&application_name={cname}", schema_url(schema));
    for delay in [5_u64, 25, 80] {
        let mut ch = Command::new(env!("CARGO_BIN_EXE_spawn"))
            .args(sargs)
            .env("SPAWN_DATABASE_URL", &curl)
            .env_remove("SPAWN_WORKSPACE_ROOT")
            .env_remove("SPAWN_DATA_ROOT")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let dl = Instant::now() + Duration::from_millis(delay);
        while Instant::now() < dl && ch.try_wait().unwrap().is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = ch.kill();
        let _ = ch.wait();
        let pg_dl = Instant::now() + Duration::from_secs(10);
        while client
            .query_one(
                "select count(*) from pg_stat_activity where application_name = $1",
                &[&cname],
            )
            .unwrap()
            .get::<_, i64>(0)
            > 0
        {
            assert!(Instant::now() < pg_dl);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let done = spawn_json(schema, &sargs);
    let m = Manifest::build(&set).unwrap();
    assert_eq!(done["snapshot"], m.digest().to_string());
    assert_eq!(
        client
            .query_one(
                "select count(*) from prov_changes where domain = 'data:set'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    Store::open(scratch.join("cas"))
        .unwrap()
        .verify_snapshot(&m.digest())
        .unwrap();
    assert_eq!(spawn_json(schema, &sargs)["recorded"], false);
}
