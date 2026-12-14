#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use super::{
    BUDGET_GAP, Mission, active_ms, budget_gap, halt_reason, merged_tree, over_budget, pinned,
    room_backoff,
};
use crate::sources::test_git as git;

fn next_seq() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn scratch(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("spawn-{tag}-{}-{}", std::process::id(), next_seq()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

pub(super) fn commit_in(directory: &str, message: &str) {
    git(&["-C", directory, "add", "-A"]).expect("add");
    git(&[
        "-C",
        directory,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "--no-gpg-sign",
        "-qm",
        message,
    ])
    .expect("commit");
}

#[test]
fn the_drain_bound_is_a_whole_number_of_seconds_up_to_a_day() {
    assert_eq!(super::drain_secs(None), Ok(7200));
    assert_eq!(super::drain_secs(Some("3")), Ok(3));
    assert_eq!(super::drain_secs(Some(" 600 ")), Ok(600));
    assert_eq!(super::drain_secs(Some("86400")), Ok(86_400));
    for bad in [
        "0",
        "86401",
        "x",
        "1.5",
        "-5",
        "+5",
        "",
        " ",
        "1e3",
        "99999999999999999999",
    ] {
        assert!(
            super::drain_secs(Some(bad))
                .expect_err(bad)
                .contains("SPAWN_INTEGRATE_DRAIN_SECS")
        );
    }
}

#[test]
fn the_gate_cap_is_one_and_more_needs_a_server_per_gate() {
    use super::{DEFAULT_GATES, MAX_GATES, gate_slots};
    assert_eq!((DEFAULT_GATES, MAX_GATES), (1, 64));
    assert_eq!(gate_slots(None, None, None), Ok(1));
    assert_eq!(gate_slots(Some("1".into()), None, None), Ok(1));
    for (flag, env) in [(Some("2"), None), (None, Some("3")), (Some("8"), Some("1"))] {
        let err = gate_slots(flag.map(Into::into), env.map(Into::into), None).unwrap_err();
        assert!(err.contains("SPAWN_TEST_DATABASE_PER_GATE=1"), "{err}");
        assert!(gate_slots(flag.map(Into::into), env.map(Into::into), Some("yes")).is_err());
    }
    assert_eq!(gate_slots(None, Some("3".into()), Some("1")), Ok(3));
    assert_eq!(
        gate_slots(Some("1".into()), Some("3".into()), Some("1")),
        Ok(1)
    );
    for wrong in ["0", "-1", "two", ""] {
        assert!(
            gate_slots(Some(wrong.into()), None, Some("1")).is_err(),
            "{wrong}"
        );
    }
    assert!(gate_slots(None, Some((MAX_GATES + 1).to_string()), Some("1")).is_err());
    assert_eq!(
        super::gate_slots_with(Some("16".into()), None, None, Some("1"), false),
        Ok(16)
    );
    let tmp = scratch("gate-override");
    let default_gate = tmp.join("default-gate.sh");
    assert_eq!(
        super::resolve_gate_script(&default_gate, &tmp),
        default_gate
    );
    let override_gate = tmp.join("gate.sh");
    std::fs::write(&override_gate, "#!/bin/sh\n").unwrap();
    assert_eq!(
        super::resolve_gate_script(&default_gate, &tmp),
        override_gate
    );
    assert!(!super::needs_test_database_with(&tmp, true));
    assert!(super::needs_test_database_with(&tmp, false));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn a_merge_git_cannot_run_is_an_error_not_a_conflict() {
    assert_eq!(
        merged_tree(Some(0), "abc123\n", ""),
        Ok(Some("abc123".to_string()))
    );
    assert_eq!(merged_tree(Some(1), "def456\nCONFLICT", ""), Ok(None));
    let unknown = merged_tree(
        Some(129),
        "",
        "error: unknown option `attr-source=abc'\nusage: git [-v | --version]",
    )
    .expect_err("exit 129");
    for needle in ["unknown option", "exited 129", "not a conflict", "2.43"] {
        assert!(unknown.contains(needle), "{unknown}");
    }
    assert!(
        merged_tree(None, "", "")
            .unwrap_err()
            .contains("killed by a signal")
    );
    for (code, stderr) in [
        (139, "Segmentation fault"),
        (128, "fatal: bad object"),
        (2, ""),
    ] {
        assert!(merged_tree(Some(code), "", stderr).is_err());
    }
}

#[test]
fn pinned_resolves_the_controller_symlink_once() {
    let base = scratch("pinned");
    std::fs::create_dir_all(base.join("spawn-one/rsi/scenarios")).unwrap();
    std::fs::create_dir_all(base.join("spawn-two/rsi/scenarios")).unwrap();
    std::os::unix::fs::symlink("spawn-one", base.join("spawn")).unwrap();
    let through = base.join("spawn/rsi/scenarios");
    let held = pinned(&through);
    assert!(held.ends_with("spawn-one/rsi/scenarios"));
    std::fs::remove_file(base.join("spawn")).unwrap();
    std::os::unix::fs::symlink("spawn-two", base.join("spawn")).unwrap();
    assert!(held.ends_with("spawn-one/rsi/scenarios"));
    assert!(pinned(&through).ends_with("spawn-two/rsi/scenarios"));
    let missing = base.join("missing/scenarios");
    assert_eq!(pinned(&missing), missing);
    std::fs::remove_dir_all(&base).unwrap();
}

#[derive(Default)]
struct TestBorderLedger(spawn_host::InMemoryRefLedger);

impl spawn_host::RefLedger for TestBorderLedger {
    fn record_snapshot(
        &self,
        id: &spawn_cas::Digest,
        git_oid: &spawn_cas::GitOid,
        tree: &spawn_cas::Digest,
        parents: &[spawn_cas::Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<spawn_cas::Digest, spawn_host::D6StoreError> {
        self.0
            .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
    }

    fn get_snapshot(
        &self,
        id: &spawn_cas::Digest,
    ) -> Result<Option<spawn_host::LedgerSnapshot>, spawn_host::D6StoreError> {
        self.0.get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &spawn_cas::GitOid,
    ) -> Result<Option<spawn_host::LedgerSnapshot>, spawn_host::D6StoreError> {
        self.0.get_snapshot_by_oid(git_oid)
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: spawn_host::D6RefKind,
        expected: Option<&spawn_cas::Digest>,
        new_snapshot: &spawn_cas::Digest,
        reason: &str,
    ) -> Result<u64, spawn_host::D6StoreError> {
        self.0
            .cas_ref(project, name, kind, expected, new_snapshot, reason)
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&spawn_cas::Digest>,
        new_snapshot: &spawn_cas::Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, spawn_host::D6StoreError> {
        let tid = expected_base.map(|_| task_id.unwrap_or(1));
        self.0
            .land_main_ref(project, name, expected_base, new_snapshot, tid, reason)
    }

    fn list_refs(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<spawn_host::LedgerRef>, spawn_host::D6StoreError> {
        self.0.list_refs(project)
    }

    fn list_projects(&self) -> Result<Vec<String>, spawn_host::D6StoreError> {
        self.0.list_projects()
    }
}

type TestD6Store = spawn_host::D6Workspace<TestBorderLedger>;

fn sync_d6_branch_to_mirror(store: &TestD6Store, mirror: &Path, agent: &str) {
    let snap = store.branch_snapshot(agent).unwrap().unwrap();
    spawn_host::GitBorderAdapter::new()
        .export_refs(
            store.store(),
            Some(store.ledger().as_ref()),
            mirror,
            &[spawn_host::BorderRefTarget {
                git_ref: format!("refs/heads/{agent}"),
                snapshot: snap.id,
            }],
        )
        .unwrap();
}

fn judged(mirror: &Path, source: &str, agent: &str) -> Option<String> {
    let mp = mirror.to_string_lossy().to_string();
    let pushed = crate::sources::fetch_pushed_into(
        mirror,
        source,
        agent,
        &format!("refs/spawn-integrate/{agent}"),
    )
    .unwrap()
    .unwrap();
    let main = git(&["--git-dir", &mp, "rev-parse", "refs/heads/main"]).unwrap();
    super::landing_candidate(&mp, &main, &pushed, "Work (task 1)\n\nThe work.\n").unwrap()
}

fn advance_unmarked_conflict_main(
    base: &Path,
    source: &str,
    mirror: &Path,
    store: &spawn_host::D6Workspace<TestBorderLedger>,
) -> String {
    let clone = base.join("clone-main");
    let clone_s = clone.to_string_lossy().to_string();
    git(&["clone", "-q", source, &clone_s]).unwrap();
    std::fs::write(clone.join("notes.txt"), "notes, revised\n").unwrap();
    std::fs::remove_file(clone.join("README.md")).unwrap();
    commit_in(&clone_s, "main moves");
    git(&["-C", &clone_s, "push", "-q", "origin", "main"]).unwrap();
    crate::sources::refresh(mirror, source).unwrap();
    let main = git(&[
        "--git-dir",
        &mirror.to_string_lossy(),
        "rev-parse",
        "refs/heads/main",
    ])
    .unwrap();
    let report = super::Judge::import_bare_d6(store, mirror, "sync mirror main to d6").unwrap();
    let new_main = &report
        .refs
        .iter()
        .find(|r| r.git_ref == "refs/heads/main")
        .unwrap()
        .snapshot;
    let prev = store.main_snapshot().unwrap().map(|s| s.id);
    store
        .land_main_snapshot(
            prev.as_ref(),
            new_main,
            prev.as_ref().map(|_| 1),
            "sync mirror main to d6",
        )
        .unwrap();
    main
}

#[test]
fn a_conflict_without_markers_is_explained_and_resolvable_without_git() {
    use crate::main_merge::{MAIN_COPIES, Merge, conflict_note, into_workspace};
    use crate::push::{Pushed, push_branch};
    use spawn_core::id::BranchName;
    use spawn_core::port::{Commit, WorkspaceStore};

    let base = scratch("conflict-unmarked");
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    let seed_s = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_s]).unwrap();
    std::fs::write(seed.join("README.md"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(seed.join("notes.txt"), "notes\n").unwrap();
    commit_in(&seed_s, "base");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_s, &source]).unwrap();
    let root = base.join("host");
    let mirror = crate::sources::ensure_mirror(&root, Some(&source)).unwrap();
    let cas = Arc::new(spawn_host::CasMerkleStore::open(root.join(".d6/cas")).unwrap());
    let ledger = Arc::new(TestBorderLedger::default());
    let store = spawn_host::D6Workspace::new(
        "conflict-unmarked",
        &root,
        cas,
        ledger,
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    );
    super::Judge::import_bare_d6(&store, &mirror, "seed from mirror").unwrap();

    let agent = "agent_unmarked";
    let branch = BranchName::new(agent).unwrap();
    store.ensure_branch(&branch, None).unwrap();
    let workspace = store.mount(&branch).unwrap();
    let ws_dir = Path::new(workspace.path());
    std::fs::remove_file(ws_dir.join("notes.txt")).unwrap();
    std::fs::write(ws_dir.join("README.md"), "one\nmine\nthree\n").unwrap();
    std::fs::write(ws_dir.join("work.txt"), "my work\n").unwrap();
    assert!(matches!(
        store.commit(&workspace, "work").unwrap(),
        Commit::Created(_)
    ));
    sync_d6_branch_to_mirror(&store, &mirror, agent);
    assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);

    let main = advance_unmarked_conflict_main(&base, &source, &mirror, &store);
    assert_eq!(judged(&mirror, &source, agent), None);

    let merge = into_workspace(&store, &mirror, &root, agent);
    let Merge::Unmarked { files, copied } = &merge else {
        panic!("no markers can show this: {merge:?}");
    };
    assert_eq!(files, &["README.md".to_string(), "notes.txt".to_string()]);
    assert_eq!(copied, &["notes.txt".to_string()]);
    assert!(!store.has_pending_merge(agent));
    let directory = root.join(agent);
    assert_eq!(
        std::fs::read_to_string(directory.join(MAIN_COPIES).join("notes.txt")).unwrap(),
        "notes, revised\n"
    );
    assert!(!directory.join("notes.txt").exists());
    let note = conflict_note(&main, &merge);
    assert!(
        note.contains("cannot show")
            && note.contains(".spawn/main")
            && note.contains("make each of notes.txt exactly main's version")
            && note.contains("delete README.md"),
        "{note}"
    );
    std::fs::copy(
        directory.join(MAIN_COPIES).join("notes.txt"),
        directory.join("notes.txt"),
    )
    .unwrap();
    std::fs::remove_file(directory.join("README.md")).unwrap();
    assert!(matches!(
        store.commit(&workspace, "resolved").unwrap(),
        Commit::Created(_)
    ));
    sync_d6_branch_to_mirror(&store, &mirror, agent);
    assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);
    assert!(judged(&mirror, &source, agent).is_some());
    store.unmount(&workspace).unwrap();
    let _ = std::fs::remove_dir_all(&base);
}

fn mission(rejections: u32, aborts: u32, floor: u32) -> Mission {
    serde_json::from_value(json!({
        "id": 1, "gate": "/g", "accept": "review",
        "gate_rejections": rejections, "gate_aborts": aborts, "scenario_floor": floor,
    }))
    .unwrap()
}

#[test]
fn aborts_halt_and_rejections_never_do_and_the_scenario_floor_holds() {
    assert_eq!(halt_reason(&mission(2, 2, 7), 7), None);
    assert!(halt_reason(&mission(0, 3, 0), 7).is_some_and(|r| r.contains("aborts")));
    assert!(halt_reason(&mission(0, 0, 7), 6).is_some_and(|r| r.contains("fell")));
    assert_eq!(halt_reason(&mission(0, 0, 0), 0), None);
    assert_eq!(halt_reason(&mission(9, 0, 0), 7), None);
    let mut one = mission(9, 0, 0);
    one.gate_rejection_objective = Some(19);
    assert_eq!(halt_reason(&one, 7), None);
    one.objectives = Some(json!({"backlog": "/b", "resident": "r"}));
    assert_eq!(halt_reason(&one, 7), None);
}

#[test]
fn no_room_backs_off_doubling_to_a_cap() {
    let minutes: Vec<u64> = (0..=6).map(|w| room_backoff(w).as_secs() / 60).collect();
    assert_eq!(minutes, [0, 5, 10, 20, 40, 40, 40]);
    assert_eq!(room_backoff(u32::MAX).as_secs(), 40 * 60);
}

const MIN: i64 = 60_000;
const GAP: i64 = 5 * MIN;

fn event(id: i64, at_ms: i64, name: &str, key: Option<&str>) -> spawn_postgres::ActivityEvent {
    spawn_postgres::ActivityEvent {
        id,
        at_ms,
        name: name.to_string(),
        key: key.map(str::to_string),
    }
}

fn steady(from_ms: i64, to_ms: i64, first_id: i64) -> Vec<spawn_postgres::ActivityEvent> {
    let mut events = Vec::new();
    let (mut at, mut id) = (from_ms, first_id);
    while at <= to_ms {
        let key = format!("t{id}");
        events.push(event(id, at, "tool.started", Some(&key)));
        events.push(event(id + 1, at + 5_000, "tool.completed", Some(&key)));
        at += 30_000;
        id += 2;
    }
    events
}

fn never_asked(_: i64, _: i64) -> Result<i64, String> {
    panic!("no gap inside an ended tool is longer than the cap")
}

#[test]
fn a_fleet_stopped_for_five_hours_puts_no_task_over_its_budget() {
    let (delivered, first_pass) = (1_794_044_765_209, 1_794_063_946_655);
    let mut events = steady(delivered + 10_000, delivered + 13 * MIN, 1);
    assert!(over_budget(&json!({"minutes": 90}), first_pass - delivered, 0).is_some());
    let active = active_ms(delivered, first_pass, &events, GAP, never_asked).unwrap();
    assert!(
        active < 13 * MIN + 2 * GAP && over_budget(&json!({"minutes": 90}), active, 0).is_none()
    );

    let last = events.last().unwrap().clone();
    events.push(event(
        last.id + 1,
        last.at_ms + 1_000,
        "tool.started",
        Some("cargo"),
    ));
    events.push(event(
        last.id + 2,
        first_pass - 2_000,
        "command.accepted",
        None,
    ));
    let active = active_ms(delivered, first_pass, &events, GAP, never_asked).unwrap();
    assert!(
        active < 13 * MIN + 3 * GAP && over_budget(&json!({"minutes": 240}), active, 0).is_none()
    );
}

#[test]
fn a_model_api_outage_counts_nothing_but_one_cap() {
    let mut events = steady(0, 10 * MIN, 1);
    let (mut id, mut at) = (1_000, 10 * MIN);
    let mut next = |name: &str, step: i64| {
        id += 1;
        at += step;
        event(id, at, name, None)
    };
    events.push(next("turn.failed", 30 * MIN));
    for _ in 0..6 {
        for (name, step) in [
            ("command.accepted", 20 * MIN),
            ("command.step", 1_000),
            ("command.finished", 1_000),
            ("turn.failed", 9 * MIN),
        ] {
            events.push(next(name, step));
        }
    }
    let last_ms = |es: &[spawn_postgres::ActivityEvent]| es.last().unwrap().at_ms;
    let before = active_ms(0, last_ms(&events), &events, GAP, never_asked).unwrap();
    assert_eq!(before, 10 * MIN + 5_000);
    events.push(next("message.received", 12 * MIN));
    assert_eq!(
        active_ms(0, last_ms(&events), &events, GAP, never_asked).unwrap(),
        before
    );
    events.push(next("tool.started", 2 * MIN));
    let after = active_ms(0, last_ms(&events), &events, GAP, never_asked).unwrap();
    assert_eq!(after, before + 2 * MIN);
    assert!(over_budget(&json!({"minutes": 20}), after, 0).is_none());
}

#[test]
fn the_budget_gap_is_a_whole_number_of_seconds() {
    assert_eq!(budget_gap(None), BUDGET_GAP);
    assert_eq!(budget_gap(Some(" 90 ")), std::time::Duration::from_secs(90));
    for bad in ["", "0", "-5", "1.5", "2m", "ten"] {
        assert_eq!(budget_gap(Some(bad)), BUDGET_GAP, "{bad:?}");
    }
}

#[test]
fn the_ready_task_follows_the_acceptance_rule() {
    let mut gated = mission(0, 0, 0);
    gated.tasks = serde_json::from_value(json!([
        {"id": 1, "agent_id": "agent_a", "session_id": "session_a", "state": "reported"},
        {"id": 2, "agent_id": "agent_b", "session_id": "session_b", "state": "accepted"},
    ]))
    .unwrap();
    assert_eq!(gated.ready().map(|t| t.id), Some(2));
    gated.accept = "gate".to_string();
    assert_eq!(gated.ready().map(|t| t.id), Some(1));
    gated.tasks.remove(0);
    assert_eq!(gated.ready().map(|t| t.id), Some(2));
}

#[test]
fn a_parked_task_is_not_ready_and_the_next_one_is() {
    let mut gated = mission(0, 0, 0);
    gated.accept = "gate".to_string();
    gated.tasks = serde_json::from_value(json!([
        {"id": 1, "agent_id": "agent_a", "session_id": "session_a", "state": "reported",
         "gate_parked_pushed": "a1", "gate_load_sensitive_pushed": "a1",
         "gate_load_sensitive_scenarios": ["099.sh", "046.sh"]},
        {"id": 2, "agent_id": "agent_b", "session_id": "session_b", "state": "reported",
         "gate_load_sensitive_scenarios": null},
    ]))
    .unwrap();
    assert_eq!(gated.ready().map(|t| t.id), Some(2));
    assert_eq!(gated.parked().map(|t| t.id).collect::<Vec<_>>(), [1]);
    gated.tasks.remove(1);
    assert_eq!(gated.ready().map(|t| t.id), None);
}

fn task_of(id: i64, objective: Option<u32>, brief: &str, report: Option<&str>) -> super::Task {
    serde_json::from_value(json!({
        "id": id, "agent_id": "agent_a", "session_id": "session_a", "state": "landing",
        "objective": objective, "brief": brief, "report": report,
    }))
    .unwrap()
}

#[test]
fn an_objective_landing_names_its_title_objective_and_task_and_summarises_the_report() {
    let report = "## Outcome\ndone\n\n## What changed\nsummary: HARBOUR.txt now holds kestrel\n\n\
                  ### Details\nOne file.\n\n## Open issues\nnone\n";
    let task = task_of(
        42,
        Some(931),
        "Objective 931: Greet the harbour with a kestrel\n\nWrite the file.\n\
         Earlier gate verdicts on this objective, newest first:\n- task 41: rejected\n",
        Some(report),
    );
    let message = super::landing_message(&task, "abc123");
    let mut lines = message.lines();
    assert_eq!(
        lines.next(),
        Some("Greet the harbour with a kestrel (objective 931, task 42)")
    );
    assert_eq!(lines.next(), Some(""));
    let body = lines.collect::<Vec<_>>().join("\n");
    assert!(body.starts_with("summary: HARBOUR.txt now holds kestrel\n\n### Details\nOne file."));
    assert!(!body.contains("## Outcome") && !body.contains("Open issues"));
    assert!(!message.contains("task 41"));
    assert!(message.ends_with("\n\nSpawn-Task: 42\nSpawn-Objective: 931\nSpawn-Head: abc123\n"));
    assert!(!spawn_host::names_files_outside_git(&message));
}

#[test]
fn a_landing_is_one_two_parent_commit_on_main_with_its_message() {
    let base = scratch("land-shape");
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    let seed_s = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_s]).unwrap();
    std::fs::write(seed.join("README.md"), "base\n").unwrap();
    commit_in(&seed_s, "base");
    let main = git(&["-C", &seed_s, "rev-parse", "HEAD"]).unwrap();
    git(&["-C", &seed_s, "checkout", "-qb", "agent_a"]).unwrap();
    std::fs::write(seed.join("one.txt"), "one\n").unwrap();
    commit_in(&seed_s, "spawn checkpoint exec_1");
    let checkpoint = git(&["-C", &seed_s, "rev-parse", "HEAD"]).unwrap();
    std::fs::write(seed.join("two.txt"), "two\n").unwrap();
    commit_in(
        &seed_s,
        &format!("spawn checkpoint exec_2\n\nSpawn-Large: {}", "b".repeat(64)),
    );
    let head = git(&["-C", &seed_s, "rev-parse", "HEAD"]).unwrap();
    git(&["-C", &seed_s, "checkout", "-q", "main"]).unwrap();
    std::fs::write(seed.join("other.txt"), "theirs\n").unwrap();
    commit_in(&seed_s, "elsewhere");
    let moved = git(&["-C", &seed_s, "rev-parse", "HEAD"]).unwrap();
    let mirror = format!("{seed_s}/.git");
    let rev = |r: String| git(&["--git-dir", &mirror, "rev-parse", &r]).unwrap();
    let task = task_of(
        9,
        Some(12),
        "Objective 12: Count the gulls",
        Some("## What changed\ngulls\n"),
    );
    let message = super::landing_message(&task, &head);

    for (main, merged) in [(main.as_str(), false), (moved.as_str(), true)] {
        let landing = super::landing_candidate(&mirror, main, &head, &message)
            .unwrap()
            .unwrap();
        assert_eq!(
            (rev(format!("{landing}^1")), rev(format!("{landing}^2"))),
            (main.into(), head.clone())
        );
        assert!(
            git(&[
                "--git-dir",
                &mirror,
                "rev-parse",
                "--verify",
                "-q",
                &format!("{landing}^3")
            ])
            .is_err()
        );
        let said = git(&["--git-dir", &mirror, "show", "-s", "--format=%B", &landing]).unwrap();
        assert_eq!(said, message.trim_end());
        assert!(said.starts_with("Count the gulls (objective 12, task 9)\n\ngulls\n"));
        assert!(!spawn_host::names_files_outside_git(&said));
        let files = git(&["--git-dir", &mirror, "ls-tree", "--name-only", &landing]).unwrap();
        if merged {
            assert_eq!(files, "README.md\none.txt\nother.txt\ntwo.txt");
        } else {
            assert_eq!(
                rev(format!("{landing}^{{tree}}")),
                rev(format!("{head}^{{tree}}"))
            );
        }
        assert_eq!(
            git(&[
                "--git-dir",
                &mirror,
                "rev-list",
                "--first-parent",
                &format!("{main}..{landing}")
            ])
            .unwrap(),
            landing
        );
        git(&[
            "--git-dir",
            &mirror,
            "merge-base",
            "--is-ancestor",
            &checkpoint,
            &landing,
        ])
        .unwrap();
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_gate_script_that_is_not_a_readable_file_refuses_the_start() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("gate-refusal");
    let cwd = Path::new("/somewhere");
    let missing = dir.join("scripts/rsi/gate.sh");
    assert_eq!(
        super::gate_refusal(&missing, false, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} does not exist (SPAWN_GATE is unset: its default \
                 scripts/rsi/gate.sh is read from the working directory /somewhere); this \
                 integrator does not start",
                missing.display()
            )
            .as_str()
        )
    );
    assert_eq!(
        super::gate_refusal(&missing, true, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} does not exist (from SPAWN_GATE); this integrator does not start",
                missing.display()
            )
            .as_str()
        )
    );
    assert_eq!(
        super::gate_refusal(&dir, true, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} is not a readable file (from SPAWN_GATE); this integrator does not start",
                dir.display()
            )
            .as_str()
        )
    );
    let gate = dir.join("gate.sh");
    std::fs::write(&gate, "exit 0\n").unwrap();
    assert_eq!(super::gate_refusal(&gate, true, cwd), None);
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&gate).is_err() {
        assert!(
            super::gate_refusal(&gate, true, cwd)
                .is_some_and(|r| r.contains("is not a readable file (from SPAWN_GATE)"))
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_start_record_names_the_process_its_ancestors_and_cgroup() {
    let dir = scratch("fake-proc");
    for (pid, comm, parent) in [
        (1u32, "systemd", 0u32),
        (40, "sshd", 1),
        (50, "st) 1 (234", 40),
        (60, "spawn", 50),
    ] {
        let p = dir.join(pid.to_string());
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
        std::fs::write(
            p.join("stat"),
            format!("{pid} ({comm}) S {parent} {pid} {pid} 0 -1 4194560 100 0 0 0\n"),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("60/cgroup"),
        "12:pids:/user.slice\n0::/user.slice/spawn-integrate.service\n",
    )
    .unwrap();
    let record = super::started_record(
        &dir,
        60,
        999,
        Some(Path::new("/w")),
        &super::Start {
            gate: Path::new("/w/scripts/rsi/gate.sh"),
            gate_from_env: true,
            root: Path::new("/w/ws"),
            once: true,
        },
    );
    assert_eq!(
        record,
        json!({
            "type": "integrator.started", "pid": 60, "ppid": 50, "parent_comm": "st) 1 (234",
            "ancestors": [{"pid": 50, "comm": "st) 1 (234"}, {"pid": 40, "comm": "sshd"}, {"pid": 1, "comm": "systemd"}],
            "cwd": "/w", "cgroup": "/user.slice/spawn-integrate.service",
            "gate": "/w/scripts/rsi/gate.sh", "gate_from_env": true, "root": "/w/ws", "once": true,
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn integrate_d6_ledger_outage_fails_closed_instead_of_falling_back_to_git() {
    use spawn_host::{
        CasMerkleStore, D6StoreError, DynRefLedger, LedgerRef, LedgerSnapshot, LocalWorkspaceStore,
        RefLedger, workspace::D6StoreOptions,
    };

    struct FaultyRefLedger;
    fn outage<T>() -> Result<T, D6StoreError> {
        Err(D6StoreError::Ledger("injected ledger outage".to_string()))
    }
    impl RefLedger for FaultyRefLedger {
        fn record_snapshot(
            &self,
            _: &spawn_cas::Digest,
            _: &spawn_cas::GitOid,
            _: &spawn_cas::Digest,
            _: &[spawn_cas::Digest],
            _: &str,
            _: i64,
        ) -> Result<spawn_cas::Digest, D6StoreError> {
            outage()
        }
        fn get_snapshot(
            &self,
            _: &spawn_cas::Digest,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            outage()
        }
        fn get_snapshot_by_oid(
            &self,
            _: &spawn_cas::GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            outage()
        }
        fn cas_ref(
            &self,
            _: &str,
            _: &str,
            _: spawn_host::D6RefKind,
            _: Option<&spawn_cas::Digest>,
            _: &spawn_cas::Digest,
            _: &str,
        ) -> Result<u64, D6StoreError> {
            outage()
        }
        fn land_main_ref(
            &self,
            _: &str,
            _: &str,
            _: Option<&spawn_cas::Digest>,
            _: &spawn_cas::Digest,
            _: Option<i64>,
            _: &str,
        ) -> Result<u64, D6StoreError> {
            outage()
        }
        fn list_refs(&self, _: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            outage()
        }
    }

    let tmp = scratch("int-d6-outage");
    let mirror_s = tmp.join("mirror.git").to_string_lossy().into_owned();
    let main_oid = "11".repeat(20);
    let faulty_root = tmp.join("faulty-root");
    let faulty_cas = Arc::new(CasMerkleStore::open(faulty_root.join(".d6/cas")).unwrap());
    let faulty_ledger: DynRefLedger = Arc::new(FaultyRefLedger);
    let repo = LocalWorkspaceStore::d6(
        &mirror_s,
        &faulty_root,
        D6StoreOptions::new(
            faulty_cas,
            faulty_ledger,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ),
    );
    let err = super::Judge::lookup_d6_snapshot(repo.d6_workspace(), &main_oid)
        .err()
        .unwrap();
    assert!(err.contains("injected ledger outage"), "{err}");
    for res in [
        super::Judge::store_tree_id(&repo, &mirror_s, &main_oid).map(|_| ()),
        super::Judge::store_conflict_markers(&repo, &mirror_s, &main_oid, &main_oid).map(|_| ()),
        super::Judge::store_patch_len(
            &repo,
            &mirror_s,
            &main_oid,
            &main_oid,
            super::MAX_PATCH_BYTES,
        )
        .map(|_| ()),
    ] {
        assert!(res.unwrap_err().contains("injected ledger outage"));
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn verify_gate_acceptance_evidence_enforces_checks_scenarios_tests_and_quarantine() {
    use spawn_core::coord::{Acceptance, NonEmpty, Text};
    let acceptance = NonEmpty::new(vec![
        Acceptance::Check {
            name: Text::new("tests").unwrap(),
        },
        Acceptance::Scenario {
            name: Text::new("040").unwrap(),
        },
        Acceptance::Test {
            name: Text::new("coord::tests::chain").unwrap(),
        },
    ])
    .unwrap();
    let good = json!({
        "verdict": "accepted", "passed": ["check-tests.sh", "040.sh"],
        "verified_tests": ["coord::tests::chain::valid_leaf"],
        "inputs": { "scenarios_sha256": "a".repeat(64) },
        "env": { "gate_script_sha256": "b".repeat(64) },
    });
    super::verify_gate_acceptance_evidence(&acceptance, &good).unwrap();
    let d1 = super::resolve_gate_verifier_digest(&good["inputs"], &good["env"]).unwrap();
    let d2 = super::resolve_gate_verifier_digest(
        &good["inputs"],
        &json!({ "gate_script_sha256": "c".repeat(64) }),
    )
    .unwrap();
    assert_ne!(d1, d2);
    for bad in [
        json!({"verdict": "accepted", "passed": ["check-tests.sh"], "reused": ["040.sh"], "verified_tests": ["coord::tests::chain::valid_leaf"]}),
        json!({"verdict": "accepted", "passed": ["check-tests.sh", "040.sh"], "quarantined": ["040.sh"], "verified_tests": ["coord::tests::chain::valid_leaf"]}),
        json!({"verdict": "accepted", "passed": ["check-tests.sh", "040.sh"]}),
        json!({"verdict": "accepted", "probe": true, "passed": ["check-tests.sh", "040.sh"], "verified_tests": ["coord::tests::chain::valid_leaf"]}),
    ] {
        assert!(super::verify_gate_acceptance_evidence(&acceptance, &bad).is_err());
    }
    let rev = NonEmpty::new(vec![Acceptance::Review {}]).unwrap();
    assert!(super::verify_gate_acceptance_evidence(&rev, &good).is_err());
    super::verify_gate_acceptance_evidence_with_review(&rev, &good, true).unwrap();
    assert!(super::resolve_gate_verifier_digest(&json!({"base": "abc"}), &good["env"]).is_err());
    assert!(super::resolve_gate_verifier_digest(&good["inputs"], &json!({})).is_err());
}

#[test]
fn rc3_abort_backoff_sequence_defaults_and_parses_overrides() {
    assert_eq!(super::abort_backoff_sequence(None), vec![15, 60, 180]);
    assert_eq!(super::abort_backoff_sequence(Some("")), vec![15, 60, 180]);
    assert_eq!(
        super::abort_backoff_sequence(Some(" 1, 2, 3 ")),
        vec![1, 2, 3]
    );
    assert_eq!(super::abort_backoff_sequence(Some("0")), vec![0]);
    assert_eq!(
        super::abort_backoff_sequence(Some("1, x, 3")),
        vec![15, 60, 180]
    );
    assert_eq!(
        super::abort_backoff_sequence(Some("1,,3")),
        vec![15, 60, 180]
    );
}
