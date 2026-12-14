//! PV3a git provenance contract matrix: landing hook parity, `blast`, `who` on squashed
//! landings, and `revert`/`split`/`compose` plans with real command execution.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use postgres::{Client, NoTls};
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use super::index::{self, Repo};
use super::plan::{self, Pick, View, Wanted};
use super::{Landed, Target, blast, record_land, source_change, who};

const SOURCE: &str = "/srv/prov-land.git";
const LATER: i64 = 1_700_000_500;

struct Scratch(PathBuf);
impl Scratch {
    fn new(case: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let p = std::env::temp_dir().join(format!(
            "spawn-prov-land-{case}-{}-{nanos:x}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).expect("scratch");
        Self(p)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_in(dir: &Path, clock: i64, args: &[&str]) -> String {
    let date = format!("{clock} +0000");
    let out = spawn_host::test_git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Work {
    dir: PathBuf,
    clock: i64,
}
impl Work {
    fn git(&self, args: &[&str]) -> String {
        git_in(&self.dir, self.clock, args)
    }
    fn write(&self, path: &str, bytes: &[u8]) {
        let p = self.dir.join(path);
        std::fs::create_dir_all(p.parent().expect("p")).expect("mk");
        std::fs::write(p, bytes).expect("w");
    }
    fn commit(&mut self, msg: &str) -> String {
        self.clock += 1;
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", msg]);
        self.git(&["rev-parse", "HEAD"])
    }
    fn git_dir(&self) -> String {
        self.dir.join(".git").display().to_string()
    }
}

fn branch(root: &Path) -> (Work, String, String, String) {
    let dir = root.join("work");
    std::fs::create_dir_all(&dir).expect("mk");
    let mut w = Work {
        dir,
        clock: 1_700_000_000,
    };
    w.git(&["init", "-q", "-b", "main"]);
    w.write("README.md", b"the project\n");
    w.write("bin.dat", b"\x00\x01\x02binary\x00");
    let import = w.commit("Initial import");
    w.git(&["checkout", "-q", "-b", "agent_a"]);
    w.write("src/a.txt", b"one\ntwo\n");
    let a1 = w.commit("spawn checkpoint exec_a1");
    w.write("src/a.txt", b"one\nTWO\n");
    w.write("src/b.txt", b"bee\n");
    w.write("bin.dat", b"\x00\x03binary again\x00");
    let a2 = w.commit("spawn checkpoint exec_a2");
    w.git(&["checkout", "-q", "main"]);
    (w, import, a1, a2)
}

fn land(w: &mut Work, a2: &str) -> (String, String) {
    let msg = format!(
        "Add a and b (task 11)\n\nWhat changed\n    Spawn-Task: 99\n\nSpawn-Task: 11\nSpawn-Head: {a2}\nSpawn-Change: {}\n",
        source_change(SOURCE, 11)
    );
    w.clock += 1;
    w.git(&["merge", "-q", "--no-ff", "-m", &msg, "agent_a"]);
    (w.git(&["rev-parse", "HEAD"]), msg)
}

fn owner_with_facts(schema: &TestSchema) -> Client {
    let mut c = Client::connect(schema.url(), NoTls).expect("pg");
    c.batch_execute(&format!(
        "set search_path to {};
         insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms) overriding system value values (1, 'prov', 'human', 0, 0);
         insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms)
         overriding system value values (11, 1, 'ephemeral', 'agent_a', 'session_a', 'a', 'human', 1000, 1000);",
        schema.name()
    )).expect("facts");
    for (seq, exec) in [(1_i64, "exec_a1"), (2, "exec_a2")] {
        c.execute("insert into spawn_events (agent_id, session_id, execution_id, source, kind, session_seq, recorded_at_ms) values ('agent_a', 'session_a', $1, 'bridge', $2, $3, 1000)", &[&exec, &json!({"name":"execution.started","detail":{}}), &seq]).expect("ev");
    }
    c
}

fn canonical(c: &mut Client) -> BTreeMap<String, Value> {
    let names: HashMap<i64, String> = c
        .query("select id, change_id || '#' || rev from prov_changes", &[])
        .expect("q")
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    c.query(
        "select change_id || '#' || rev, spawn_prov_canonical(id) from prov_changes",
        &[],
    )
    .expect("q")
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

fn domain() -> String {
    index::domain_of(SOURCE)
}
fn index_now(store: &PostgresStore, git_dir: &str) -> index::Summary {
    let mut repo = Repo::open(git_dir).expect("repo");
    index::index(store, &mut repo, &domain()).expect("idx")
}

#[test]
fn landing_hook_parity_blast_and_squashed_who_matrix() {
    let sc = Scratch::new("hook-blast");
    let (mut work, import, a1, a2) = branch(&sc.0);
    let git_dir = work.git_dir();
    let (hooked, fresh, failed) = (
        TestSchema::new("prov_land_hook"),
        TestSchema::new("prov_land_fresh"),
        TestSchema::new("prov_land_failed"),
    );
    let (hs, frs, fs) = (hooked.store(), fresh.store(), failed.store());
    let (mut hc, mut frc, mut fc) = (
        owner_with_facts(&hooked),
        owner_with_facts(&fresh),
        owner_with_facts(&failed),
    );
    assert_eq!(
        (
            index_now(&hs, &git_dir).imports,
            index_now(&fs, &git_dir).imports
        ),
        (1, 1)
    );
    let (landing, msg) = land(&mut work, &a2);

    // Hook parity, idempotence, fresh domain, failed hook handoff, and `show` edges.
    let Ok(Landed::Recorded(s)) = record_land(&hs, Path::new(&git_dir), SOURCE, &landing) else {
        panic!("hook failed")
    };
    assert_eq!((s.edits, s.lands), (2, 1));
    assert_eq!(
        record_land(&hs, Path::new(&git_dir), SOURCE, &landing),
        Ok(Landed::Already)
    );
    let after = canonical(&mut hc);
    assert_eq!(
        (index_now(&hs, &git_dir).recorded(), canonical(&mut hc)),
        (0, after.clone())
    );
    let Ok(Landed::Recorded(sf)) = record_land(&frs, Path::new(&git_dir), SOURCE, &landing) else {
        panic!("fresh failed")
    };
    assert_eq!(
        (
            sf.imports,
            sf.edits,
            sf.lands,
            index_now(&frs, &git_dir).recorded(),
            canonical(&mut frc)
        ),
        (1, 2, 1, 0, after.clone())
    );
    super::HOOK_UNREACHABLE.with(|d| d.set(true));
    assert!(record_land(&fs, Path::new(&git_dir), SOURCE, &landing).is_err());
    super::HOOK_UNREACHABLE.with(|d| d.set(false));
    assert!(
        canonical(&mut fc)
            .keys()
            .all(|k| !k.starts_with(&source_change(SOURCE, 11)))
    );
    let later = index_now(&fs, &git_dir);
    assert_eq!(
        (later.edits, later.lands, canonical(&mut fc)),
        (2, 1, after)
    );

    let shown = super::show(&hs, &Target::Commit(landing.clone())).expect("show");
    assert_eq!(shown["changes"][0]["change"]["kind"], "land");
    assert_eq!(
        shown["changes"][0]["edges"][0]["dst"],
        source_change(SOURCE, 11)
    );
    let ck = super::show(&hs, &Target::Commit(a1.clone())).expect("ck");
    assert_eq!(
        (
            &ck["changes"][0]["change"]["change_id"],
            &ck["changes"][0]["change"]["attributed"]
        ),
        (&json!(source_change(SOURCE, 11)), &json!("host"))
    );
    verify_blast_and_squashed_who(
        &mut work,
        &hs,
        &sc.0,
        [&import, &a1, &landing, &msg],
        &shown,
    );
}

fn verify_blast_and_squashed_who(
    work: &mut Work,
    hs: &PostgresStore,
    root: &Path,
    [import, a1, landing, msg]: [&str; 4],
    shown: &Value,
) {
    let git_dir = work.git_dir();
    work.write("src/a.txt", b"one\nTWO\nthree\n");
    let own = work.commit("main's own");
    assert_eq!(index_now(hs, &git_dir).imports, 1);
    let b = blast(hs, &Target::Commit(a1.to_string())).expect("blast");
    let res = |k: &str| {
        b[k].as_array()
            .expect("a")
            .iter()
            .map(|r| r["change"]["result"].as_str().expect("s").to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        (&b["indexed"], res("later"), res("landed_by"), &b["used"]),
        (
            &json!(true),
            vec![
                index::git1(&work.git(&["rev-parse", "agent_a"])),
                index::git1(&own)
            ],
            vec![index::git1(landing)],
            &json!([])
        )
    );
    assert!(
        b["radius"]
            .as_array()
            .expect("r")
            .iter()
            .any(|n| n["via"] == "includes" && n["depth"] == 1)
    );
    assert_eq!(
        blast(hs, &Target::Task(11)).expect("t")["changes"]
            .as_array()
            .map(Vec::len),
        Some(3)
    );
    assert_eq!(
        blast(hs, &Target::Task(404)).expect("none")["indexed"],
        false
    );

    let clone = root.join("squashed.git");
    git_in(
        root,
        LATER,
        &[
            "clone",
            "-q",
            "--bare",
            &git_dir,
            &clone.display().to_string(),
        ],
    );
    let tree = git_in(
        &clone,
        LATER,
        &["rev-parse", &format!("{landing}^{{tree}}")],
    );
    let squashed = git_in(
        &clone,
        1_800_000_000,
        &["commit-tree", &tree, "-p", import, "-m", msg],
    );
    git_in(&clone, LATER, &["update-ref", "refs/heads/main", &squashed]);
    let repo = Repo::open(&clone.display().to_string()).expect("clone");
    let land_ch = shown["changes"][0]["change"].clone();
    for path in ["src/b.txt", "bin.dat", "src/b.txt:1"] {
        let said = who(hs, &repo, &domain(), path).expect("who");
        assert_eq!(
            (
                &said["commit"],
                &said["via"],
                &said["change"],
                &said["task_id"]
            ),
            (&json!(squashed), &json!("trailers"), &land_ch, &json!(11))
        );
    }
}

fn run_commands(clone: &Path, commands: &Value) {
    for cmd in commands.as_array().expect("cmds") {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(cmd.as_str().expect("s"))
            .current_dir(clone)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", clone)
            .output()
            .expect("sh");
        assert!(
            out.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn plans_execute_exact_trees_without_mutating_repo_and_parse_helpers() {
    let sc = Scratch::new("plan");
    let (mut work, import, a1, a2) = branch(&sc.0);
    let (landing, _) = land(&mut work, &a2);
    work.write("README.md", b"the project, again\n");
    let own = work.commit("main's own");
    work.write("src/a.txt", b"zero\none\nTWO\n");
    let edited = work.commit("main edits a.txt");
    let git_dir = work.git_dir();
    let holdings = || {
        (
            git_in(
                Path::new(&git_dir),
                LATER,
                &["--git-dir", &git_dir, "for-each-ref"],
            ),
            git_in(
                Path::new(&git_dir),
                LATER,
                &[
                    "--git-dir",
                    &git_dir,
                    "cat-file",
                    "--batch-all-objects",
                    "--batch-check",
                ],
            ),
        )
    };
    let before = holdings();
    let view = View::of(&git_dir).expect("view");
    let landed = Pick {
        label: "landing".into(),
        base: import.clone(),
        result: landing.clone(),
        merge: true,
    };

    let hand = sc.0.join("hand");
    git_in(
        &sc.0,
        LATER,
        &["clone", "-q", &git_dir, &hand.display().to_string()],
    );
    let rev = plan::revert(&view, &own, &landed).expect("revert");
    assert_eq!(rev["conflicts"], json!([]));
    git_in(&hand, LATER, &["switch", "-q", "--detach", &own]);
    git_in(
        &hand,
        LATER,
        &["revert", "--no-commit", "-m", "1", &landing],
    );
    assert_eq!(git_in(&hand, LATER, &["write-tree"]), rev["tree"]);
    git_in(&hand, LATER, &["reset", "-q", "--hard"]);
    run_commands(&hand, &rev["commands"]);

    let conf = plan::revert(&view, &edited, &landed).expect("conflict");
    assert_eq!(
        (&conf["tree"], &conf["conflicts"]),
        (&Value::Null, &json!(["src/a.txt"]))
    );

    verify_plan_split_compose_refusals(&view, &hand, &landed, [&import, &a1, &a2, &landing]);
    let vp = view.path();
    assert!(plan::exists(&view));
    drop(view);
    assert!(!Path::new(&vp).exists());
    assert_eq!(holdings(), before);
}

fn verify_plan_split_compose_refusals(
    view: &View,
    hand: &Path,
    landed: &Pick,
    [import, a1, a2, landing]: [&str; 4],
) {
    let sp = plan::split(view, landed, &["src".into()]).expect("split");
    assert_eq!(
        (&sp["parts"][0]["paths"], &sp["parts"][1]["paths"]),
        (&json!(["src/a.txt", "src/b.txt"]), &json!(["bin.dat"]))
    );
    run_commands(hand, &sp["parts"][0]["commands"]);
    run_commands(hand, &sp["parts"][1]["commands"]);
    assert_eq!(
        sp["parts"][1]["tree"],
        git_in(hand, LATER, &["rev-parse", &format!("{landing}^{{tree}}")])
    );
    assert!(plan::split(view, landed, &["nowhere".into()]).is_err());
    assert!(plan::split(view, landed, &["src".into(), "bin.dat".into()]).is_err());

    let comp = plan::compose(
        view,
        import,
        &[
            Pick {
                label: "a1".into(),
                base: import.into(),
                result: a1.into(),
                merge: false,
            },
            Pick {
                label: "a2".into(),
                base: a1.into(),
                result: a2.into(),
                merge: false,
            },
        ],
    )
    .expect("compose");
    assert_eq!(
        comp["tree"],
        git_in(hand, LATER, &["rev-parse", &format!("{a2}^{{tree}}")])
    );
    run_commands(hand, &comp["commands"]);

    for (w, bin) in [("bin.dat:1-2", true), ("src/a.txt:2", false)] {
        let wanted = plan::wanted_paths(w);
        let [Wanted::Part { path, lines }] = wanted.as_slice() else {
            panic!("{w}")
        };
        let r = plan::refusal(view, "split", landed, path, lines);
        assert_eq!(
            (&r["refused"], &r["granularity"], &r["binary"]),
            (&json!(true), &json!("file"), &json!(bin))
        );
    }
}

#[test]
fn plan_parse_helpers_and_spawn_change_contract() {
    // Path parsing, shell quoting, and Spawn-Change last-paragraph rule.
    assert_eq!(
        plan::wanted_paths(" src/, a.rs:3 ,b.rs:10-20,c:d.rs,e.rs:x,, "),
        vec![
            Wanted::Whole("src".into()),
            Wanted::Part {
                path: "a.rs".into(),
                lines: "3".into()
            },
            Wanted::Part {
                path: "b.rs".into(),
                lines: "10-20".into()
            },
            Wanted::Whole("c:d.rs".into()),
            Wanted::Whole("e.rs:x".into()),
        ]
    );
    assert_eq!(
        (plan::shell_quoted("a/b.rs"), plan::shell_quoted("it's")),
        ("a/b.rs".into(), r"'it'\''s'".into())
    );
    let id = source_change(SOURCE, 11);
    let m = format!(
        "T\n\n    Spawn-Change: {id}\n\nSpawn-Task: 11\nSpawn-Head: {}\nSpawn-Change: {id}\n",
        "a".repeat(40)
    );
    assert_eq!(
        (
            super::spawn_changes(&m),
            super::spawn_changes(&format!("Spawn-Change: {id}")),
            index::trailers(&m).task
        ),
        (vec![id.clone()], vec![], Some(11))
    );
    assert_eq!(id, index::change_id(&domain(), "edit:task:11"));
}
