use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::json;
use spawn_postgres::testing::TestSchema;

use crate::Flags;
use crate::test_scratch::TestScratch;

use super::{ensure_redispatch_root, moved, push, push_deadline, task_restart_with_root};

fn flags(words: &[&str]) -> Flags {
    Flags::parse(&words.iter().map(ToString::to_string).collect::<Vec<_>>()).expect("flags")
}

fn run_git(cwd: Option<&Path>, args: &[&str]) -> String {
    let mut cmd = spawn_host::test_git_command();
    if let Some(dir) = cwd {
        cmd.arg("-C").arg(dir);
    }
    let out = cmd.args(args).output().expect("run git");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn has_ref(source: &str, reference: &str) -> bool {
    spawn_host::test_git_command()
        .args([
            "--git-dir",
            source,
            "rev-parse",
            "--verify",
            "--quiet",
            reference,
        ])
        .output()
        .is_ok_and(|out| out.status.success())
}

struct PushRepo {
    scratch: TestScratch,
    source: String,
    work: String,
    commit: String,
}

fn push_repo(tag: &str) -> PushRepo {
    let scratch = TestScratch::new("audit32-push", tag);
    let bare = scratch.0.join("source.git");
    let work = scratch.0.join("work");
    let (bare_s, work_s) = (bare.display().to_string(), work.display().to_string());
    run_git(None, &["init", "--bare", &bare_s]);
    run_git(None, &["clone", "--quiet", &bare_s, &work_s]);
    run_git(Some(&work), &["checkout", "-B", "main"]);
    std::fs::write(work.join("base.txt"), "base\n").expect("base file");
    run_git(Some(&work), &["add", "base.txt"]);
    run_git(Some(&work), &["commit", "-qm", "base"]);
    run_git(
        Some(&work),
        &["push", "--quiet", "origin", "main:refs/heads/main"],
    );
    std::fs::write(work.join("next.txt"), "next\n").expect("next file");
    run_git(Some(&work), &["add", "next.txt"]);
    run_git(Some(&work), &["commit", "-qm", "next"]);
    let commit = run_git(Some(&work), &["rev-parse", "HEAD"]);
    PushRepo {
        scratch,
        source: bare_s,
        work: work_s,
        commit,
    }
}

fn push_args(repo: &PushRepo) -> Flags {
    flags(&[
        "--source",
        &repo.source,
        "--commit",
        &repo.commit,
        "--repo",
        &repo.work,
    ])
}

#[test]
fn push_checks_source_auth_before_mutating_the_source_repo() {
    let schema = TestSchema::new("audit32_push_auth");
    let store = schema.store();
    let repo = push_repo("auth");
    let err = push(&store, &push_args(&repo)).expect_err("source without a mission is refused");
    assert!(err.contains("no mission is on the source"), "{err}");
    let reference = crate::integrate::owner::owner_ref(&repo.commit);
    assert!(
        !has_ref(&repo.source, &reference),
        "source repo must not be mutated before owner/source auth"
    );
    assert_eq!(
        store
            .source_pushes_pending()
            .expect("pending")
            .as_array()
            .map(Vec::len),
        Some(0)
    );
}

#[test]
fn push_ignores_source_repo_hooks_and_records_the_request() {
    let schema = TestSchema::new("audit32_push_hook");
    let store = schema.store();
    let repo = push_repo("hook");
    let marker = repo.scratch.0.join("hook-ran");
    let hook = Path::new(&repo.work).join(".git/hooks/pre-push");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\necho ran > '{}'\nexit 1\n", marker.display()),
    )
    .expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    store
        .mission_add("push hook", &json!([repo.source]), "human")
        .expect("mission");
    push(&store, &push_args(&repo)).expect("push succeeds despite repo hook");
    assert!(!marker.exists(), "pre-push hook must not run");
    let reference = crate::integrate::owner::owner_ref(&repo.commit);
    assert_eq!(
        run_git(None, &["--git-dir", &repo.source, "rev-parse", &reference]),
        repo.commit
    );
    assert_eq!(
        store
            .source_pushes_pending()
            .expect("pending")
            .as_array()
            .map(Vec::len),
        Some(1)
    );
}

#[test]
fn push_withdraws_the_pending_request_when_git_mutation_fails() {
    let schema = TestSchema::new("audit32_push_rollback");
    let store = schema.store();
    let repo = push_repo("rollback");
    let hook = Path::new(&repo.source).join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    store
        .mission_add("push rollback", &json!([repo.source]), "human")
        .expect("mission");
    let err = push(&store, &push_args(&repo)).expect_err("refused git push");
    assert!(err.contains("withdrawn"), "{err}");
    assert!(
        store
            .source_pushes_pending()
            .expect("pending")
            .as_array()
            .is_none_or(Vec::is_empty),
        "pending request must be withdrawn"
    );
    let reference = crate::integrate::owner::owner_ref(&repo.commit);
    assert!(!has_ref(&repo.source, &reference));
}

#[test]
fn mission_push_wait_is_bounded_and_never_overflows_instant() {
    assert!(push_deadline(&flags(&[])).expect("absent").is_none());
    assert!(
        push_deadline(&flags(&["--wait", "0"]))
            .expect("zero")
            .is_some()
    );
    assert!(
        push_deadline(&flags(&["--wait", "60"]))
            .expect("sixty")
            .is_some()
    );
    for bad in [
        "-1",
        "abc",
        "86401",
        "99999999999999999999",
        "18446744073709551615",
    ] {
        let err = push_deadline(&flags(&["--wait", bad])).expect_err(bad);
        assert!(err.contains("--wait"), "{bad}: {err}");
    }
}

#[test]
fn mission_moved_requires_canonical_lowercase_commit_shas() {
    let schema = TestSchema::new("audit32_moved");
    let store = schema.store();
    let good = "a".repeat(40);
    let upper = "A".repeat(40);
    for bad in ["HEAD~1", upper.as_str(), "1234", "deadbeef"] {
        let words = [
            "--source",
            "/srv/audit32-source",
            "--from",
            bad,
            "--to",
            good.as_str(),
        ];
        let err = moved(&store, &flags(&words)).expect_err(bad);
        assert!(err.contains("--from is a full commit id"), "{bad}: {err}");
    }
    let words = [
        "--source",
        "/srv/audit32-source",
        "--from",
        good.as_str(),
        "--to",
        "HEAD~1",
    ];
    let err = moved(&store, &flags(&words)).expect_err("ref name as --to");
    assert!(err.contains("--to is a full commit id"), "{err}");
}

#[test]
fn task_restart_prechecks_root_for_dead_remote_delivery_without_wedging() {
    let schema = TestSchema::new("audit32_restart_root");
    let store = schema.store();
    let mission = store
        .mission_add("restart root", &json!([]), "human")
        .expect("mission");
    let task = store
        .task_assign(mission, "ephemeral", "worker", "brief", "default")
        .expect("task");
    let mut admin = postgres::Client::connect(schema.url(), postgres::NoTls).expect("admin");
    admin
        .batch_execute(&format!("set search_path to {}", schema.name()))
        .expect("schema");
    let job = "agent-audit32dead1";
    admin
        .execute(
            "insert into spawn_remote_jobs (job_id, kind, state, mission_id, task_id, spec, enqueued_at_ms) \
             values ($1, 'agent', 'dead_letter', $2, $3, $4, 1000)",
            &[
                &job,
                &mission,
                &task,
                &json!({"timeout_s": 60, "inputs": {}}),
            ],
        )
        .expect("remote job");
    admin
        .query_one(
            "select spawn_control_record($1)",
            &[&json!({"type": "task.delivered", "id": task, "remote_job": job})],
        )
        .expect("remote delivery record");
    assert!(ensure_redispatch_root(&store, task).is_err());
    let err = task_restart_with_root(&store, task, None, None).expect_err("missing root refused");
    assert!(err.contains("--root"), "{err}");
    let state: String = admin
        .query_one("select state from mission_tasks where id = $1", &[&task])
        .expect("state")
        .get(0);
    assert_eq!(
        state, "delivered",
        "refused restart must not mutate the task"
    );
    let restarted: i64 = admin
        .query_one(
            "select count(*) from spawn_events e where e.session_id = 'session_control' \
               and e.event_name = 'control.recorded' \
               and e.kind #>> '{detail,record,type}' = 'task.restarted' \
               and e.kind #>> '{detail,record,task}' = $1",
            &[&task.to_string()],
        )
        .expect("count")
        .get(0);
    assert_eq!(restarted, 0, "pre-check must run before the restart commit");

    let answer = task_restart_with_root(
        &store,
        task,
        None,
        Some(std::path::PathBuf::from("/nonexistent/audit32-root")),
    )
    .expect("post-commit redispatch failure is reported in the answer");
    assert_eq!(answer["redispatch"], json!(true));
    assert!(
        answer["redispatch_error"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "{answer}"
    );
}

fn map_unused(
    _: &spawn_postgres::PostgresStore,
    _: Option<i64>,
    _: usize,
) -> Result<serde_json::Value, String> {
    Err("unused".to_string())
}

#[test]
fn project_up_validates_gate_directory_and_rejects_unknown_flags() {
    let scratch = TestScratch::new("audit32-project", "gate");
    let missing = scratch.0.join("missing-gate").display().to_string();
    let args = vec![
        "up".to_string(),
        "--source".to_string(),
        "/srv/audit32".to_string(),
        "--gate".to_string(),
        missing,
    ];
    let err = crate::objectives::project::command(&args, map_unused).expect_err("missing gate");
    assert!(
        err.contains("--gate") && err.contains("is not a directory"),
        "{err}"
    );
    let gate_dir = scratch.0.join("gate");
    std::fs::create_dir(&gate_dir).expect("gate dir");
    assert_eq!(
        crate::missions::absolute_directory("gate", &gate_dir.display().to_string()).expect("dir"),
        std::path::absolute(&gate_dir)
            .expect("absolute")
            .display()
            .to_string()
    );
    let unknown = vec![
        "up".to_string(),
        "--source".to_string(),
        "/srv/audit32".to_string(),
        "--placemnt".to_string(),
        "local".to_string(),
    ];
    let err = crate::objectives::project::command(&unknown, map_unused).expect_err("unknown flag");
    assert!(err.contains("unknown flag --placemnt"), "{err}");
}

#[test]
fn commands_reject_unknown_flags_before_opening_the_store() {
    let err = crate::missions::mission(&[
        "list".to_string(),
        "--sources".to_string(),
        "/tmp".to_string(),
    ])
    .expect_err("mission unknown flag");
    assert!(err.contains("unknown flag --sources"), "{err}");
    let err = crate::missions::mission(&[
        "configure".to_string(),
        "--id".to_string(),
        "1".to_string(),
        "--placemnt".to_string(),
        "local".to_string(),
    ])
    .expect_err("configure unknown flag");
    assert!(err.contains("unknown flag --placemnt"), "{err}");
    let err = crate::missions::task(&[
        "assign".to_string(),
        "--mission".to_string(),
        "1".to_string(),
        "--placemnt".to_string(),
        "local".to_string(),
    ])
    .expect_err("task unknown flag");
    assert!(err.contains("unknown flag --placemnt"), "{err}");
    let err = crate::missions::resident(&[
        "propose".to_string(),
        "--name".to_string(),
        "r".to_string(),
        "--event".to_string(),
        "1".to_string(),
    ])
    .expect_err("resident unknown flag");
    assert!(err.contains("unknown flag --event"), "{err}");
    let err = crate::commands::inspect::tail(&flags(&["--session", "session_x", "--event", "3"]))
        .expect_err("tail unknown flag");
    assert!(err.contains("unknown flag --event"), "{err}");
    let err = crate::commands::inspect::fleet(&flags(&["--sources", "/tmp"]))
        .expect_err("fleet unknown flag");
    assert!(err.contains("unknown flag --sources"), "{err}");
    let err = crate::commit_map::command(&[
        "load".to_string(),
        "/nonexistent/audit32-map".to_string(),
        "--source".to_string(),
        "/srv/audit32".to_string(),
        "--sources".to_string(),
        "/tmp".to_string(),
    ])
    .expect_err("commit-map unknown flag");
    assert!(err.contains("unknown flag --sources"), "{err}");
}
