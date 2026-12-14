//! CLI usage, `spawn ack` word handling, offline/PG JSON read schemas,
//! operator `status`/`say`/`submit` resolution, and `task commits`/`diff`/`land` E2E contracts.

#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spawn-help-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        Self(dir)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn(args: &[&str], extra: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(args)
        .env_clear()
        .envs(extra.iter().copied())
        .output()
        .expect("run spawn")
}

fn spawn_json(args: &[&str], extra: &[(&str, &str)]) -> Value {
    let out = spawn(args, extra);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json")
}

fn schema_url(schema: &spawn_postgres::testing::TestSchema) -> String {
    let base = schema.url();
    format!(
        "{base}{}options=-csearch_path%3D{}",
        if base.contains('?') { '&' } else { '?' },
        schema.name()
    )
}

fn run_git(cwd: Option<&Path>, args: &[&str]) -> String {
    let mut cmd = spawn_host::test_git_command();
    if let Some(p) = cwd {
        cmd.arg("-C").arg(p);
    }
    let out = cmd.args(args).output().expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn cli_usage_missing_db_ack_help_word_and_offline_json_schemas() {
    let nowhere = [("SPAWN_DATABASE_URL", "postgres://nobody@127.0.0.1:1/none")];
    for args in [
        &["--help"][..],
        &["-h"],
        &["help"],
        &["status", "--help"],
        &["say", "--help"],
        &["submit", "--help"],
        &["task", "--help"],
        &["task", "land", "--help"],
        &["task", "remote", "--help"],
    ] {
        let out = spawn(args, &nowhere);
        assert_eq!(
            (out.status.code(), out.stderr.is_empty()),
            (Some(0), true),
            "{args:?}"
        );
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("usage: spawn <init-db|"));
    }
    let no_cmd = spawn(&[], &[]);
    assert_eq!(no_cmd.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&no_cmd.stderr).contains("spawn.env"));

    let bad_remote = spawn(&["task", "remote", "--id", "7", "--attended", "mac24"], &[]);
    assert!(
        bad_remote.status.code() != Some(0)
            && String::from_utf8_lossy(&bad_remote.stderr).contains("not --attended")
    );

    for args in [
        &["status"][..],
        &["say", "agent_supervisor", "hi"],
        &["fleet"],
        &["task", "list"],
    ] {
        let out = spawn(args, &[]);
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("SPAWN_DATABASE_URL is not set; "));
    }

    // `--help` inside `spawn ack` why is recorded as the ack why, not treated as help.
    let s = ScratchDir::new("ack");
    let ws = s.0.join("agent_worker_help_1");
    std::fs::create_dir_all(&ws).unwrap();
    let pane = [
        ("SPAWN_AGENT_ID", "agent_worker_help_1"),
        ("SPAWN_EXECUTION_ID", "exec_1"),
        ("SPAWN_WORKSPACE", ws.to_str().unwrap()),
    ];
    let ack_out = spawn(
        &["ack", "99", "declined", "see", "--help", "for", "why"],
        &pane,
    );
    assert_eq!(ack_out.status.code(), Some(0));
    let files: Vec<_> = std::fs::read_dir(ws.join(".spawn/acks"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let ack: Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(
        (&ack["command_id"], &ack["outcome"], &ack["why"]),
        (&json!(99), &json!("declined"), &json!("see --help for why"))
    );
    assert_eq!(spawn(&["ack", "--help"], &pane).status.code(), Some(0));

    // Offline features check/scan/graph JSON contracts against repo root.
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let reg = root.join("docs/feature-map/registry.json");
    let (rs, regs) = (root.to_str().unwrap(), reg.to_str().unwrap());
    for sub in ["check", "scan"] {
        let r = spawn_json(
            &["features", sub, "--root", rs, "--registry", regs, "--json"],
            &[],
        );
        assert!(
            r["counts"]["in_scope"].is_u64()
                && r["bidirectional_index"]["file_to_features"].is_object()
        );
    }
    let g = spawn_json(
        &[
            "features",
            "graph",
            "--root",
            rs,
            "--registry",
            regs,
            "--json",
        ],
        &[],
    );
    assert_eq!(
        (
            &g["schema_version"],
            &g["level"],
            g["feature_edges"].is_array()
        ),
        (&json!(1), &json!("feature"), true)
    );
}

fn verify_empty_db_read_schemas(env: &[(&str, &str)]) {
    assert_eq!(
        spawn_json(&["status", "--json"], env)["summary"]["sessions_total"],
        0
    );
    assert_eq!(
        spawn_json(&["mission", "list", "--json"], env)["missions"],
        json!([])
    );
    let ep = spawn_json(&["mission", "episodes", "--verify-parity", "--json"], env);
    assert_eq!(
        (&ep["parity_ok"], &ep["summary"]["total"]),
        (&json!(true), &json!(0))
    );
    assert_eq!(
        spawn_json(&["grade", "status", "--json"], env)["calibration_window"]["min_window_days"],
        28
    );
    assert_eq!(spawn_json(&["node", "list", "--json"], env), json!([]));
    assert_eq!(spawn_json(&["alerts", "--once", "--json"], env), json!([]));
    assert_eq!(
        spawn_json(&["verify", "list"], env)["unverified"],
        json!([])
    );
    let sc_dir = ScratchDir::new("scorecard");
    let sc = spawn_json(
        &["scorecard", "--json", "--root", sc_dir.0.to_str().unwrap()],
        env,
    );
    assert!(
        sc["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["scope"] == "fleet")
    );
}

fn verify_say_and_submit_contracts(env: &[(&str, &str)]) {
    let say = spawn_json(&["say", "agent_supervisor", "check main", "--json"], env);
    assert_eq!(
        (&say["session_id"], &say["action"], &say["principal"]),
        (&json!("session_sup_live"), &json!("input"), &json!("human"))
    );
    assert_eq!(
        spawn(&["say", "agent_worker_stopped", "fail"], env)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        spawn_json(
            &[
                "say",
                "agent_worker_stopped",
                "ok",
                "--session",
                "session_worker_stopped",
                "--key",
                "k-stop",
                "--json"
            ],
            env
        )["session_id"],
        "session_worker_stopped"
    );
    let sub_args = [
        "submit",
        "--agent",
        "agent_supervisor",
        "--session",
        "session_sup_live",
        "--key",
        "sub-1",
        "--action",
        r#"{"type":"input","text":"x"}"#,
    ];
    let (s1, s2) = (spawn(&sub_args, env), spawn(&sub_args, env));
    assert_eq!((s1.status.code(), s1.stdout), (Some(0), s2.stdout));
    assert_eq!(
        spawn(
            &[
                "submit",
                "--agent",
                "agent_supervisor",
                "--action",
                r#"{"type":"input","text":"smart"}"#
            ],
            env
        )
        .status
        .code(),
        Some(0)
    );
    assert_eq!(
        spawn(
            &[
                "submit",
                "--agent",
                "agent_worker_stopped",
                "--action",
                r#"{"type":"input","text":"fail"}"#
            ],
            env
        )
        .status
        .code(),
        Some(1)
    );
}

fn seed_operator_sessions(store: &spawn_postgres::PostgresStore) {
    use spawn_core::event::{ENGINE, EndCause, EventKind, ModelProfile, NewEvent, Source};
    use spawn_core::id::{AgentId, CommandId, ExecutionId, SessionId, WorkspaceId};
    use spawn_core::port::EventLog;

    for (a, s, id, live) in [
        ("agent_supervisor", "session_sup_live", 1u64, true),
        ("agent_worker_stopped", "session_worker_stopped", 2, false),
    ] {
        let (aid, sid, eid) = (
            AgentId::new(a).unwrap(),
            SessionId::new(s).unwrap(),
            ExecutionId::for_command(CommandId(id)),
        );
        store
            .append(NewEvent {
                agent_id: aid.clone(),
                session_id: sid.clone(),
                execution_id: Some(eid.clone()),
                source: Source::Claude,
                source_event_id: Some(format!("s-{id}")),
                kind: EventKind::ExecutionStarted {
                    engine: ENGINE.into(),
                    workspace: WorkspaceId::new("1:/workspaces/1").unwrap(),
                    command_id: CommandId(id),
                    fork: None,
                    model: ModelProfile::Default,
                    transcript_from: None,
                    launch: None,
                },
            })
            .unwrap();
        if !live {
            store
                .append(NewEvent {
                    agent_id: aid,
                    session_id: sid,
                    execution_id: Some(eid),
                    source: Source::Bridge,
                    source_event_id: Some(format!("e-{id}")),
                    kind: EventKind::ExecutionEnded {
                        cause: EndCause::Exited,
                        exit_code: Some(0),
                        signal: None,
                        evidence: None,
                    },
                })
                .unwrap();
        }
    }
}

#[test]
fn postgres_read_schemas_and_operator_status_say_submit_contracts() {
    let schema = spawn_postgres::testing::TestSchema::new("help_operator_cli");
    let store = schema.store();
    let db_url = schema_url(&schema);
    let env = [("SPAWN_DATABASE_URL", db_url.as_str())];
    verify_empty_db_read_schemas(&env);
    seed_operator_sessions(&store);
    let m = store
        .mission_add("Operator CLI status", &json!([]), "human")
        .unwrap();
    let t = store
        .task_assign_with(
            m,
            "ephemeral",
            "w1",
            "Check overview\nDetail",
            "default",
            false,
            false,
        )
        .unwrap();
    store.alert_record(&json!({"type": "alert.fired", "key": "op-open-1", "kind": "memory_low", "subject": "host", "text": "Open", "evidence": {"secret_field": "never-echoed"}})).unwrap();
    store.alert_record(&json!({"type": "alert.fired", "key": "op-clr-1", "kind": "disk_low", "subject": "host", "text": "Cleared", "evidence": {}})).unwrap();
    store.alert_record(&json!({"type": "alert.cleared", "key": "op-clr-1", "kind": "disk_low", "subject": "host", "text": "Cleared", "cleared_evidence": {}})).unwrap();

    let st = spawn_json(&["status", "--json"], &env);
    assert_eq!(
        (
            &st["summary"]["sessions_total"],
            &st["summary"]["sessions_live"],
            &st["summary"]["open_tasks"],
            &st["summary"]["open_alerts"],
            st["sessions"].as_array().unwrap().len(),
            &st["tasks"][0]["id"],
            &st["alerts"][0]["key"]
        ),
        (
            &json!(2),
            &json!(1),
            &json!(1),
            &json!(1),
            1,
            &json!(t),
            &json!("op-open-1")
        )
    );
    assert_eq!(
        spawn_json(&["status", "--json", "--all"], &env)["sessions"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let human = String::from_utf8_lossy(&spawn(&["status"], &env).stdout).into_owned();
    assert!(
        human.contains("session_sup_live")
            && !human.contains("session_worker_stopped")
            && !human.contains("never-echoed")
    );
    verify_say_and_submit_contracts(&env);
}

fn verify_land_ff_squash_and_conflicts(
    bare: &std::path::Path,
    work: &std::path::Path,
    base_sha: &str,
    h1: &str,
    tasks: [i64; 5],
    env: &[(&str, &str)],
) {
    let [t1, t2, _, t4, t5] = tasks;
    let bare_main = || {
        run_git(
            None,
            &[
                "--git-dir",
                bare.to_str().unwrap(),
                "rev-parse",
                "refs/heads/main",
            ],
        )
    };
    assert_eq!(
        spawn_json(
            &["task", "land", &t1.to_string(), "--dry-run", "--json"],
            env
        )["can_land"],
        true
    );
    assert_eq!(bare_main(), base_sha);
    assert_eq!(
        spawn_json(
            &["task", "land", &t1.to_string(), "--ff-only", "--json"],
            env
        )["new_main_sha"],
        h1
    );
    assert_eq!(bare_main(), h1);
    assert_eq!(
        spawn(&["task", "land", &t2.to_string(), "--ff-only"], env)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        spawn(
            &["task", "land", &t2.to_string(), "--ff-only", "--squash"],
            env
        )
        .status
        .code(),
        Some(1)
    );
    let sq = spawn_json(
        &["task", "land", &t2.to_string(), "--squash", "--json"],
        env,
    );
    let new_main = bare_main();
    assert_eq!(
        (&sq["landed"], &sq["new_main_sha"]),
        (&json!(true), &json!(new_main))
    );
    let log_msg = run_git(
        None,
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "log",
            "-1",
            "--format=%B",
            &new_main,
        ],
    );
    assert!(
        log_msg.contains("Add feature two")
            && log_msg.contains(&format!("Spawn-Task: {t2}"))
            && !log_msg.contains("spawn checkpoint")
    );

    run_git(Some(work), &["fetch", "origin", "main"]);
    run_git(Some(work), &["checkout", "-B", "madv", &new_main]);
    std::fs::write(work.join("README.md"), "main change\n").unwrap();
    run_git(Some(work), &["add", "README.md"]);
    run_git(Some(work), &["commit", "-m", "main"]);
    let cbase = run_git(Some(work), &["rev-parse", "HEAD"]);
    run_git(
        Some(work),
        &["push", "origin", &format!("{cbase}:refs/heads/main")],
    );
    assert_eq!(
        spawn(&["task", "land", &t4.to_string(), "--squash"], env)
            .status
            .code(),
        Some(1)
    );
    assert_eq!(bare_main(), cbase);
    assert!(
        String::from_utf8_lossy(&spawn(&["task", "commits", "999999"], env).stderr)
            .contains("not found")
            && String::from_utf8_lossy(&spawn(&["task", "commits", &t5.to_string()], env).stderr)
                .contains("no preserved ref")
    );
}

fn init_bare_mission_repo(s: &ScratchDir) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let (bare, work) = (s.0.join("mission.git"), s.0.join("seed"));
    run_git(None, &["init", "--bare", bare.to_str().unwrap()]);
    run_git(
        None,
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    run_git(Some(&work), &["checkout", "-B", "main"]);
    std::fs::write(work.join("README.md"), "base\n").unwrap();
    run_git(Some(&work), &["add", "README.md"]);
    run_git(Some(&work), &["commit", "-m", "init"]);
    let base_sha = run_git(Some(&work), &["rev-parse", "HEAD"]);
    run_git(Some(&work), &["push", "origin", "main:refs/heads/main"]);
    (bare, work, base_sha)
}

fn push_task_branch(
    work: &std::path::Path,
    base_sha: &str,
    file: &str,
    body: &str,
    msg: &str,
    ckpt: bool,
    dest: &str,
) -> String {
    run_git(Some(work), &["checkout", "-B", "wb", base_sha]);
    std::fs::write(work.join(file), body).unwrap();
    run_git(Some(work), &["add", file]);
    run_git(Some(work), &["commit", "-m", msg]);
    if ckpt {
        std::fs::write(work.join(format!("{file}.ckpt")), "c\n").unwrap();
        run_git(Some(work), &["add", "."]);
        run_git(Some(work), &["commit", "-m", "spawn checkpoint exec_1"]);
    }
    let sha = run_git(Some(work), &["rev-parse", "HEAD"]);
    run_git(Some(work), &["push", "origin", &format!("{sha}:{dest}")]);
    sha
}

fn verify_commits_and_diff(
    t1: i64,
    t2: i64,
    t3: i64,
    h1: &str,
    a2: &str,
    a3: &str,
    env: &[(&str, &str)],
) {
    let c1 = spawn_json(&["task", "commits", &t1.to_string(), "--json"], env);
    assert_eq!(
        (
            &c1["head_sha"],
            &c1["commit_count"],
            &c1["author_commit_count"],
            &c1["checkpoint_commit_count"]
        ),
        (&json!(h1), &json!(2), &json!(1), &json!(1))
    );
    assert_eq!(
        spawn_json(&["task", "commits", &t2.to_string(), "--json"], env)["resolved_ref"],
        spawn_host::workspace_rules::worker_head_ref(a2)
    );
    assert_eq!(
        spawn_json(&["task", "commits", &t3.to_string(), "--json"], env)["resolved_ref"],
        format!("refs/heads/spawn/{a3}")
    );
    assert!(
        String::from_utf8_lossy(&spawn(&["task", "diff", &t1.to_string()], env).stdout)
            .contains("+f1")
            && String::from_utf8_lossy(
                &spawn(&["task", "diff", &t1.to_string(), "--stat"], env).stdout
            )
            .contains("insertions(+)")
    );
}

#[test]
fn task_commits_diff_and_land_postgres_and_bare_git_contracts() {
    let schema = spawn_postgres::testing::TestSchema::new("help_task_land");
    let store = schema.store();
    let (db_url, path_env) = (
        schema_url(&schema),
        std::env::var("PATH").unwrap_or_default(),
    );
    let env = [
        ("SPAWN_DATABASE_URL", db_url.as_str()),
        ("PATH", path_env.as_str()),
        ("TMPDIR", "/tmp"),
    ];
    let s = ScratchDir::new("task-land");
    let (bare, work, base_sha) = init_bare_mission_repo(&s);

    let m = store
        .mission_add("Land E2E", &json!([bare.to_str().unwrap()]), "human")
        .unwrap();
    let assign = |w: &str| {
        store
            .task_assign_with(m, "ephemeral", w, w, "default", false, false)
            .unwrap()
    };
    let tasks = [
        assign("w1"),
        assign("w2"),
        assign("w3"),
        assign("w4"),
        assign("w5"),
    ];
    let [t1, t2, t3, t4, _] = tasks;
    let agent = |id: i64| {
        store.objective_task(id).unwrap().unwrap()["agent_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (a2, a3) = (agent(t2), agent(t3));
    let mut h1 = String::new();
    for (i, (file, body, msg, ckpt, dest)) in [
        (
            "feat1.txt",
            "f1\n",
            "Add feature one",
            true,
            spawn_host::workspace_rules::task_head_ref(t1, "head"),
        ),
        (
            "feat2.txt",
            "f2\n",
            "Add feature two",
            true,
            spawn_host::workspace_rules::worker_head_ref(&a2),
        ),
        (
            "feat3.txt",
            "f3\n",
            "Add feature three",
            false,
            format!("refs/heads/spawn/{a3}"),
        ),
        (
            "README.md",
            "worker\n",
            "Conflict",
            false,
            spawn_host::workspace_rules::task_head_ref(t4, "head"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let sha = push_task_branch(&work, &base_sha, file, body, msg, ckpt, &dest);
        if i == 0 {
            h1 = sha;
        }
    }
    verify_commits_and_diff(t1, t2, t3, &h1, &a2, &a3, &env);
    verify_land_ff_squash_and_conflicts(&bare, &work, &base_sha, &h1, tasks, &env);
}
