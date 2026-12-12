#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::{
    BUDGET_GAP, Freshness, Mission, NO_TEST_DATABASE, aborted, active_ms, budget_gap, floor_gone,
    floor_reason, freshness, gates_at_once, halt_reason, markers_note, merged_tree,
    needs_test_database, no_room, over_budget, pinned, report_freshness, room_backoff, room_wait,
    short_of_room, task_scenario, waits_for_gate, wall_clock_minutes,
    withheld_without_test_database,
};
use crate::gate::{GateFailure, Shortfall};
use serde_json::json;

/// SPAWN_INTEGRATE_DRAIN_SECS: unset is two hours; a whole number of
/// seconds from 1 to a day is taken; anything else refuses to start,
/// naming the variable.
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
        let error = super::drain_secs(Some(bad)).expect_err(bad);
        assert!(error.contains("SPAWN_INTEGRATE_DRAIN_SECS"), "{error}");
    }
}

/// The integrator's pid file is its pid and start time, nothing else.
#[test]
fn a_pid_file_names_a_pid_and_its_start_time() {
    assert_eq!(super::read_pid_file("4242 991\n"), Some((4242, 991)));
    assert_eq!(super::read_pid_file("4242\n"), None);
    assert_eq!(super::read_pid_file("4242 991 7\n"), None);
    assert_eq!(super::read_pid_file("x 991\n"), None);
    assert_eq!(super::read_pid_file(""), None);
}

/// `spawn integrate --drain` finds the integrator by its pid file: this
/// process runs, a start time that is not its own (a pid used again)
/// is gone, and a root without the file has no integrator.
#[test]
fn a_drain_request_needs_the_running_integrator_of_its_root() {
    let pid = std::process::id();
    let ticks = super::warm::start_ticks(pid).expect("start time");
    assert!(super::still_runs(pid, ticks));
    assert!(!super::still_runs(pid, ticks + 1));
    let root = std::env::temp_dir().join(format!("spawn-drain-root-{pid}"));
    let _ = std::fs::remove_dir_all(&root);
    let error = super::request_drain(&root).expect_err("no pid file");
    assert!(error.contains("no integrator runs"), "{error}");
    std::fs::create_dir_all(&root).expect("root");
    std::fs::write(root.join(super::PID_FILE), format!("{pid} {}\n", ticks + 1)).expect("pid file");
    let error = super::request_drain(&root).expect_err("gone");
    assert!(error.contains("is gone"), "{error}");
    super::write_pid_file(&root);
    assert_eq!(
        super::read_pid_file(
            &std::fs::read_to_string(root.join(super::PID_FILE)).expect("written")
        ),
        Some((pid, ticks))
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn disk_short(free_kb: u64, min_gb: u64, tmpdir: &str) -> Shortfall {
    Shortfall::Disk {
        free_kb,
        min_gb,
        tmpdir: tmpdir.to_string(),
    }
}

/// One gate at a time unless the test server is per gate: more is
/// refused without the opt-in, whatever asks for it.
#[test]
fn the_gate_cap_is_one_and_more_needs_a_server_per_gate() {
    use super::{DEFAULT_GATES, MAX_GATES, gate_slots};
    let per_gate = || Some("1");
    assert_eq!(gate_slots(None, None, None), Ok(1));
    assert_eq!(DEFAULT_GATES, 1);
    assert_eq!(gate_slots(Some("1".into()), None, None), Ok(1));
    for (flag, env) in [(Some("2"), None), (None, Some("3")), (Some("8"), Some("1"))] {
        let refused = gate_slots(flag.map(Into::into), env.map(Into::into), None);
        assert!(
            refused
                .as_ref()
                .is_err_and(|error| error.contains("SPAWN_TEST_DATABASE_PER_GATE=1")),
            "{flag:?} {env:?}: {refused:?}"
        );
        assert!(gate_slots(flag.map(Into::into), env.map(Into::into), Some("yes")).is_err());
    }
    assert_eq!(gate_slots(None, Some("3".into()), per_gate()), Ok(3));
    assert_eq!(
        gate_slots(Some("1".into()), Some("3".into()), per_gate()),
        Ok(1),
        "the flag first"
    );
    for wrong in ["0", "-1", "two", ""] {
        assert!(
            gate_slots(Some(wrong.into()), None, per_gate()).is_err(),
            "{wrong}"
        );
    }
    assert!(gate_slots(None, Some((MAX_GATES + 1).to_string()), per_gate()).is_err());
    assert_eq!(MAX_GATES, 64);
    assert_eq!(
        super::gate_slots_with(Some("16".into()), None, None, Some("1"), false),
        Ok(16)
    );
    let tmp = std::env::temp_dir().join(format!("spawn-gate-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("tmp scenarios");
    let default_gate = tmp.join("default-gate.sh");
    assert_eq!(
        super::resolve_gate_script(&default_gate, &tmp),
        default_gate
    );
    let override_gate = tmp.join("gate.sh");
    std::fs::write(&override_gate, "#!/bin/sh\n").expect("override");
    assert_eq!(
        super::resolve_gate_script(&default_gate, &tmp),
        override_gate
    );
    assert!(!super::needs_test_database_with(&tmp, true));
    assert!(super::needs_test_database_with(&tmp, false));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Only exit 1 is a conflict: a merge-tree git cannot run (an unknown
/// option, a crash, a signal) is an error carrying git's message.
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
    .expect_err("exit 129 is no conflict");
    assert!(unknown.contains("unknown option"), "{unknown}");
    assert!(unknown.contains("exited 129"), "{unknown}");
    assert!(unknown.contains("not a conflict"), "{unknown}");
    assert!(unknown.contains("2.43"), "{unknown}");
    let crash = merged_tree(None, "", "").expect_err("a signal is no conflict");
    assert!(crash.contains("killed by a signal"), "{crash}");
    assert!(merged_tree(Some(139), "", "Segmentation fault").is_err());
    assert!(merged_tree(Some(128), "", "fatal: bad object").is_err());
    assert!(merged_tree(Some(2), "", "").is_err());
}

#[test]
fn unrelated_histories_from_merge_tree_is_reported_explicitly() {
    let err = merged_tree(
        Some(128),
        "",
        "fatal: refusing to merge unrelated histories\n",
    )
    .expect_err("unrelated histories must fail");
    assert!(err.contains("exited 128"), "{err}");
    assert!(err.contains("unrelated histories"), "{err}");
    assert!(!err.contains("2.43"), "{err}");
    assert!(!err.contains("Spawn needs git"), "{err}");
}

#[test]
fn a_task_scenario_is_read_from_the_mission_s_scenarios_as_they_are_now() {
    let now = std::path::Path::new("/live/controllers/spawn-abc/rsi/scenarios");
    assert_eq!(
        task_scenario(now, Some("/home/owner/projects/Spawn/rsi/scenarios/007.sh")),
        Some(now.join("007.sh"))
    );
    assert_eq!(task_scenario(now, None), None);
    assert_eq!(task_scenario(now, Some("/")), None);
}

/// deploy/deploy.sh tells a binary whose gates outlive it by the words
/// it says at start ([`super::UNITS_LINE`]): the two must not drift.
#[test]
fn deploy_reads_the_words_the_integrator_says_of_its_units() {
    let deploy = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/deploy.sh"),
    )
    .expect("deploy/deploy.sh");
    let words = super::UNITS_LINE
        .split(':')
        .next()
        .expect("the words before the colon");
    assert!(
        deploy.contains(&format!("grep -aqF '{words}")),
        "deploy.sh greps for {words:?}"
    );
}

#[test]
fn pinned_resolves_the_controller_symlink_once() {
    let base = std::env::temp_dir().join(format!("spawn-pinned-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("spawn-one/rsi/scenarios")).expect("one");
    std::fs::create_dir_all(base.join("spawn-two/rsi/scenarios")).expect("two");
    std::os::unix::fs::symlink("spawn-one", base.join("spawn")).expect("link");
    let through = base.join("spawn/rsi/scenarios");
    let held = pinned(&through);
    assert!(
        held.ends_with("spawn-one/rsi/scenarios"),
        "{}",
        held.display()
    );
    // The switch: what was pinned stays the first controller's.
    std::fs::remove_file(base.join("spawn")).expect("unlink");
    std::os::unix::fs::symlink("spawn-two", base.join("spawn")).expect("relink");
    assert!(held.ends_with("spawn-one/rsi/scenarios"));
    assert!(pinned(&through).ends_with("spawn-two/rsi/scenarios"));
    // A path that does not resolve stays as named.
    let missing = base.join("missing/scenarios");
    assert_eq!(pinned(&missing), missing);
    std::fs::remove_dir_all(&base).expect("clean");
}

/// A request names its commit by its full hash only (SHA-1 or SHA-256),
/// never by an option or a revision expression.
#[test]
fn an_owner_request_names_its_commit_by_full_hash() {
    use super::owner::{full_hash, owner_ref};
    assert!(full_hash(&"a1".repeat(20)));
    assert!(full_hash(&"0f".repeat(32)));
    for bad in [
        "HEAD",
        "--all",
        "main",
        &"A1".repeat(20),
        &"a1".repeat(19),
        "",
        &"g".repeat(40),
    ] {
        assert!(!full_hash(bad), "{bad}");
    }
    assert_eq!(owner_ref("abc"), "refs/spawn-owner/abc");
}

/// The merge that lands the owner's commit says it is the owner's
/// landing, names the request and the commit's subject (bounded), and
/// carries the request and the commit as trailers.
#[test]
fn an_owner_landing_merge_names_its_request_and_the_commits_subject() {
    let message = super::owner::owner_message(42, "c0ffee", "ba5e", "owner: the contract\n");
    assert!(
        message.starts_with("Owner landing (request 42): owner: the contract\n\n"),
        "{message}"
    );
    assert!(
        message.contains("c0ffee") && message.contains("ba5e"),
        "{message}"
    );
    assert!(
        message.ends_with("\n\nSpawn-Owner-Request: 42\nSpawn-Owner-Commit: c0ffee\n"),
        "{message}"
    );
    let long = super::owner::owner_message(1, "c", "m", &"x".repeat(500));
    let first = long.lines().next().expect("a first line");
    assert!(first.chars().count() < 140, "{first}");
}

/// Commit everything in the checkout `directory`.
pub(super) fn commit_in(directory: &str, message: &str) {
    let git = crate::sources::test_git;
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

/// What the integrator does with an agent's push that passed: fetch it
/// into its own ref, build the landing ([`super::landing_candidate`]),
/// move the source's main and the mirror's as `land` does.
fn land_as_the_integrator(mirror: &std::path::Path, source: &str, agent: &str, task: i64) {
    let git = crate::sources::test_git;
    let mirror_path = mirror.to_string_lossy().to_string();
    let tracking = format!("refs/spawn-integrate/{agent}");
    let pushed = crate::sources::fetch_pushed_into(mirror, source, agent, &tracking)
        .expect("fetch")
        .expect("pushed");
    let main = git(&["--git-dir", &mirror_path, "rev-parse", "refs/heads/main"]).expect("main");
    let message = format!("Work (task {task})\n\nThe work.\n");
    let candidate = super::landing_candidate(&mirror_path, &main, &pushed, &message)
        .expect("candidate")
        .expect("no conflict");
    assert_ne!(candidate, pushed, "a landing of its own");
    let to_main = format!("{candidate}:refs/heads/main");
    git(&["--git-dir", &mirror_path, "push", "-q", source, &to_main]).expect("land");
    git(&[
        "--git-dir",
        &mirror_path,
        "update-ref",
        "refs/heads/main",
        &candidate,
    ])
    .expect("mirror main");
}

/// After a landing, the agent's pushed branch is not left behind: the
/// integrator writes no ref of the agent, and the Bridge's next merge of
/// main is a new commit (which `MissionWorkspaces` marks for the
/// pusher), so `spawn/<agent>` contains main again once pushed. Both
/// landing shapes that are not the branch head itself: a commit without
/// the large-file trailer, and a merge with a main that moved.
fn add_large_trailer_head(mirror_path: &str, agent: &str) {
    use crate::sources::test_git as git;
    let reference = format!("refs/heads/{agent}");
    let head = git(&["--git-dir", mirror_path, "rev-parse", &reference]).expect("rev-parse");
    let message = format!("work\n\nSpawn-Large: {}", "a".repeat(64));
    let named = git(&[
        "--git-dir",
        mirror_path,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit-tree",
        &format!("{head}^{{tree}}"),
        "-p",
        &head,
        "-m",
        &message,
    ])
    .expect("a head with the trailer");
    git(&[
        "--git-dir",
        mirror_path,
        "update-ref",
        &reference,
        &named,
        &head,
    ])
    .expect("move the branch");
}

#[test]
fn a_landing_reaches_the_agents_pushed_branch_through_the_next_merge() {
    use crate::push::{Pushed, push_branch};
    use crate::sources::{ensure_mirror, test_git as git};
    use spawn_core::id::BranchName;
    use spawn_core::port::{BaseMerge, Commit, WorkspaceStore};

    // Removed when the test ends (kept when it fails).
    let base = spawn_host::Scratch::new("spawn-land-push");
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    commit_in(&seed_path, "base");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_path, &source]).expect("bare source");
    let root = base.join("host");
    let mirror = ensure_mirror(&root, Some(&source)).expect("mirror");
    let mirror_path = mirror.to_string_lossy().to_string();
    let store = d6_store_for_mirror(&root, &mirror, "land-push");
    let rev = |reference: &str| {
        git(&["--git-dir", &mirror_path, "rev-parse", reference]).expect("rev-parse")
    };
    let source_rev = |reference: &str| {
        git(&["--git-dir", &source, "rev-parse", reference]).expect("rev-parse on source")
    };

    for (task, agent, main_moves) in [(1, "agent_large", false), (2, "agent_late", true)] {
        let branch = BranchName::new(agent).expect("valid branch");
        store.ensure_branch(&branch, None).expect("branch");
        let workspace = store.mount(&branch).expect("mount");
        let directory = std::path::Path::new(workspace.path());
        std::fs::write(directory.join(format!("{agent}.txt")), "work\n").expect("write");
        assert!(matches!(
            store.commit(&workspace, "work").expect("commit"),
            Commit::Created(_)
        ));
        sync_d6_branch_to_mirror(&store, &mirror, agent);
        if !main_moves {
            // A head an earlier version wrote, naming large files kept
            // outside git: the landing is a commit of its own, without
            // the trailer.
            add_large_trailer_head(&mirror_path, agent);
        }
        assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);
        if main_moves {
            // Main moved since the worker started.
            let clone = base.join(format!("clone-{agent}"));
            let clone_path = clone.to_string_lossy().to_string();
            git(&["clone", "-q", &source, &clone_path]).expect("clone");
            std::fs::write(clone.join("other.txt"), "theirs\n").expect("write");
            commit_in(&clone_path, "elsewhere");
            git(&["-C", &clone_path, "push", "-q", "origin", "main"]).expect("push main");
            crate::sources::refresh(&mirror, &source).expect("refresh");
        }

        let agent_head = rev(&format!("refs/heads/{agent}"));
        land_as_the_integrator(&mirror, &source, agent, task);
        assert_eq!(
            rev(&format!("refs/heads/{agent}")),
            agent_head,
            "the integrator moves no ref of the agent"
        );
        if !main_moves {
            sync_d6_branch_to_mirror(&store, &mirror, agent);
        }
        sync_mirror_main_to_d6(&store, &mirror);

        // The Bridge's next merge of main is a new commit, and once
        // pushed the agent's branch on the source holds the landing.
        let BaseMerge::Merged { commit, .. } = store.merge_base(&workspace).expect("merge") else {
            panic!("the landing is new to the branch");
        };
        sync_d6_branch_to_mirror(&store, &mirror, agent);
        assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);
        let pushed_now = source_rev(&format!("refs/heads/spawn/{agent}"));
        assert_eq!(pushed_now, commit.as_str());
        git(&[
            "--git-dir",
            &source,
            "merge-base",
            "--is-ancestor",
            &source_rev("refs/heads/main"),
            &pushed_now,
        ])
        .expect("spawn/<agent> contains main");
        store.unmount(&workspace).expect("unmount");
    }
}

#[derive(Default)]
pub(super) struct TestBorderLedger(spawn_host::InMemoryRefLedger);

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

pub(super) type TestD6Store = spawn_host::D6Workspace<TestBorderLedger>;

pub(super) fn d6_store_for_mirror(
    root: &std::path::Path,
    mirror: &std::path::Path,
    project: &str,
) -> TestD6Store {
    std::fs::create_dir_all(root).expect("create workspace root");
    let cas = std::sync::Arc::new(
        spawn_host::CasMerkleStore::open(root.join(".d6/cas")).expect("open cas"),
    );
    let ledger = std::sync::Arc::new(TestBorderLedger::default());
    spawn_host::GitBorderAdapter::new()
        .import_bare_repo(&cas, ledger.as_ref(), project, mirror, "seed from mirror")
        .expect("import bare repo");
    spawn_host::D6Workspace::new(
        project,
        root,
        cas,
        ledger,
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
}

pub(super) fn sync_d6_branch_to_mirror(store: &TestD6Store, mirror: &std::path::Path, agent: &str) {
    let snap = store
        .branch_snapshot(agent)
        .expect("branch snap")
        .expect("branch present in D6");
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
        .expect("export branch to mirror");
}

fn build_mirror_commit_tree(
    cas: &spawn_host::CasMerkleStore,
    mirror_s: &str,
    hex: &str,
) -> spawn_cas::Digest {
    let ls_out = crate::sources::controller_git()
        .args(["--git-dir", mirror_s, "ls-tree", "-r", "-z", hex])
        .output()
        .expect("ls-tree");
    assert!(ls_out.status.success(), "ls-tree {hex} failed");
    let mut mutations = Vec::new();
    for rec in ls_out.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
        let tab = rec
            .iter()
            .position(|&b| b == b'\t')
            .expect("tab in ls-tree");
        let meta = std::str::from_utf8(&rec[..tab]).expect("utf8 ls-tree meta");
        let path_bytes = &rec[tab + 1..];
        let parts: Vec<&str> = meta.split(' ').collect();
        assert_eq!(parts.len(), 3, "unexpected ls-tree meta {meta:?}");
        let (mode, blob_hex) = (parts[0], parts[2]);
        let blob_out = crate::sources::controller_git()
            .args(["--git-dir", mirror_s, "cat-file", "blob", blob_hex])
            .output()
            .expect("cat-file blob");
        assert!(blob_out.status.success(), "cat-file blob {blob_hex} failed");
        let (digest, size) = cas.put_bytes_blob(&blob_out.stdout).expect("put blob");
        let kind = match mode {
            "100755" => spawn_cas::TreeEntryKind::Executable,
            "120000" => spawn_cas::TreeEntryKind::Symlink,
            _ => spawn_cas::TreeEntryKind::File,
        };
        let segments: Vec<Vec<u8>> = path_bytes
            .split(|&b| b == b'/')
            .map(<[u8]>::to_vec)
            .collect();
        mutations.push(spawn_cas::TreeMutation::Upsert {
            path: segments,
            kind,
            id: digest.as_bytes(),
            size,
        });
    }
    cas.apply_mutations(&spawn_cas::empty_tree_digest(), &mutations)
        .expect("apply_mutations")
}

fn import_mirror_commit_to_d6(store: &TestD6Store, mirror_s: &str, hex: &str) -> spawn_cas::Digest {
    use spawn_host::RefLedger as _;

    let oid = spawn_cas::GitOid::parse_hex(hex).expect("parse commit oid");
    if let Some(existing) = store
        .ledger()
        .get_snapshot_by_oid(&oid)
        .expect("lookup snapshot")
    {
        return existing.id;
    }

    let out = crate::sources::controller_git()
        .args(["--git-dir", mirror_s, "cat-file", "commit", hex])
        .output()
        .expect("cat-file commit");
    assert!(out.status.success(), "cat-file commit {hex} failed");
    let raw = out.stdout;
    let first_nl = raw.iter().position(|&b| b == b'\n').expect("tree header");
    assert!(
        raw[..first_nl].starts_with(b"tree "),
        "expected tree header"
    );
    let mut pos = first_nl + 1;
    let mut parent_oids = Vec::new();
    let mut parents = Vec::new();
    while let Some(rel) = raw[pos..].iter().position(|&b| b == b'\n') {
        let line = &raw[pos..pos + rel];
        if let Some(p_bytes) = line.strip_prefix(b"parent ") {
            let p_hex = std::str::from_utf8(p_bytes).expect("utf8 parent oid");
            let p_oid = spawn_cas::GitOid::parse_hex(p_hex).expect("parse parent oid");
            let p_snap = store
                .ledger()
                .get_snapshot_by_oid(&p_oid)
                .expect("lookup parent snapshot")
                .expect("parent snapshot must already be recorded");
            parent_oids.push(p_oid);
            parents.push(p_snap.id);
            pos += rel + 1;
        } else {
            break;
        }
    }
    let commit_body = raw[pos..].to_vec();

    let cas = store.store();
    let tree = build_mirror_commit_tree(cas, mirror_s, hex);
    let snap = spawn_cas::Snapshot {
        tree: tree.clone(),
        parents: parents.clone(),
        commit_body,
    };
    let snap_id = cas.cas().put_merkle_snapshot(&snap).expect("put snapshot");
    let projected = cas
        .project_snapshot_oid(&snap, &parent_oids)
        .expect("project snapshot oid");
    assert_eq!(projected, oid, "projected oid mismatch for {hex}");
    cas.cas().sync_store().expect("sync store");
    store
        .ledger()
        .record_snapshot(
            &snap_id,
            &oid,
            &tree,
            &parents,
            store.project_name(),
            1_700_000_000_000,
        )
        .expect("record snapshot")
}

pub(super) fn sync_mirror_main_to_d6(store: &TestD6Store, mirror: &std::path::Path) {
    let mirror_s = mirror.to_string_lossy();
    let rev_list = crate::sources::test_git(&[
        "--git-dir",
        &mirror_s,
        "rev-list",
        "--topo-order",
        "--reverse",
        "refs/heads/main",
    ])
    .expect("rev-list main");
    let mut tip = None;
    for hex in rev_list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        tip = Some(import_mirror_commit_to_d6(store, &mirror_s, hex));
    }
    if let Some(new_main) = tip {
        let prev_main = store.main_snapshot().expect("main").map(|s| s.id);
        if prev_main.as_ref() != Some(&new_main) {
            store
                .land_main_snapshot(
                    prev_main.as_ref(),
                    &new_main,
                    prev_main.as_ref().map(|_| 1),
                    "sync mirror main to d6",
                )
                .expect("land mirror main");
        }
    }
}

/// A source with `README.md` and `notes.txt` on main, its mirror under a
/// host root, and that host's store: `(base, source, root, mirror, store)`.
fn world(
    tag: &str,
) -> (
    std::path::PathBuf,
    String,
    std::path::PathBuf,
    std::path::PathBuf,
    TestD6Store,
) {
    use crate::sources::{ensure_mirror, test_git as git};
    let base = std::env::temp_dir().join(format!("spawn-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("README.md"), "one\ntwo\nthree\n").expect("write");
    std::fs::write(seed.join("notes.txt"), "notes\n").expect("write");
    commit_in(&seed_path, "base");
    let source = base.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_path, &source]).expect("bare source");
    let root = base.join("host");
    let mirror = ensure_mirror(&root, Some(&source)).expect("mirror");
    let store = d6_store_for_mirror(&root, &mirror, tag);
    (base, source, root, mirror, store)
}

/// Main moves on the source by `change` in a clone, and the mirror
/// follows; main's new commit.
fn main_moves(
    base: &std::path::Path,
    source: &str,
    mirror: &std::path::Path,
    change: impl Fn(&std::path::Path),
) -> String {
    use crate::sources::test_git as git;
    let clone = base.join(format!("clone-{}", fastrand_name()));
    let clone_path = clone.to_string_lossy().to_string();
    git(&["clone", "-q", source, &clone_path]).expect("clone");
    change(&clone);
    commit_in(&clone_path, "main moves");
    git(&["-C", &clone_path, "push", "-q", "origin", "main"]).expect("push main");
    crate::sources::refresh(mirror, source).expect("refresh");
    git(&[
        "--git-dir",
        &mirror.to_string_lossy(),
        "rev-parse",
        "refs/heads/main",
    ])
    .expect("main")
}

fn fastrand_name() -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed).to_string()
}

/// An agent's branch with one checkpoint by `work`, mounted, and pushed
/// as `spawn/<agent>`: its workspace.
fn agent_with_work(
    store: &TestD6Store,
    mirror: &std::path::Path,
    source: &str,
    agent: &str,
    work: impl Fn(&std::path::Path),
) -> spawn_core::id::WorkspaceId {
    use crate::push::{Pushed, push_branch};
    use spawn_core::id::BranchName;
    use spawn_core::port::{Commit, WorkspaceStore};
    let branch = BranchName::new(agent).expect("valid branch");
    store.ensure_branch(&branch, None).expect("branch");
    let workspace = store.mount(&branch).expect("mount");
    work(std::path::Path::new(workspace.path()));
    assert!(matches!(
        store.commit(&workspace, "work").expect("commit"),
        Commit::Created(_)
    ));
    sync_d6_branch_to_mirror(store, mirror, agent);
    assert_eq!(push_branch(mirror, source, agent), Pushed::Done);
    workspace
}

/// What one integrator pass judges of `agent`'s push against the
/// mirror's main: the landing candidate, `None` for a conflict.
fn judged(mirror: &std::path::Path, source: &str, agent: &str) -> Option<String> {
    let mirror_path = mirror.to_string_lossy().to_string();
    let pushed = crate::sources::fetch_pushed_into(
        mirror,
        source,
        agent,
        &format!("refs/spawn-integrate/{agent}"),
    )
    .expect("fetch")
    .expect("pushed");
    let main =
        crate::sources::test_git(&["--git-dir", &mirror_path, "rev-parse", "refs/heads/main"])
            .expect("main");
    super::landing_candidate(&mirror_path, &main, &pushed, "Work (task 1)\n\nThe work.\n")
        .expect("candidate")
}

/// The whole loop of a conflict: the verdict merges main into the idle
/// workspace with markers and leaves the merge pending, its note names
/// the marked file, a report before they are resolved is sent back, the
/// checkpoint that resolves them has main as its second parent, and that
/// work lands.
#[test]
#[allow(clippy::too_many_lines)]
fn a_conflict_verdict_leaves_markers_the_resolution_merges_main_and_lands() {
    use crate::main_merge::{Merge, conflict_note, into_workspace};
    use crate::push::{Pushed, push_branch};
    use crate::sources::test_git as git;
    use spawn_core::port::{Commit, WorkspaceStore};

    let (base, source, root, mirror, store) = world("conflict-loop");
    let mirror_path = mirror.to_string_lossy().to_string();
    let agent = "agent_resident";
    let workspace = agent_with_work(&store, &mirror, &source, agent, |directory| {
        std::fs::write(
            directory.join("README.md"),
            "one\nTWO by the agent\nthree\n",
        )
        .expect("write");
    });
    let main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(clone.join("README.md"), "one\nTWO on main\nthree\n").expect("write");
    });
    sync_mirror_main_to_d6(&store, &mirror);
    assert_eq!(judged(&mirror, &source, agent), None, "a conflict verdict");

    // The verdict's merge, before the note is written.
    let merge = into_workspace(&store, &mirror, &root, agent);
    assert_eq!(
        merge,
        Merge::Marked {
            files: vec!["README.md".to_string()]
        }
    );
    assert!(
        store.has_pending_merge(agent),
        "main waits as the second parent"
    );
    let readme = std::fs::read_to_string(root.join(agent).join("README.md")).expect("read");
    assert!(
        readme.contains("<<<<<<<") && readme.contains("TWO on main"),
        "{readme}"
    );
    let note = conflict_note(&main, &merge);
    assert!(
        note.contains("README.md")
            && note.contains("carry conflict markers")
            && note.contains(&main)
            && !note.contains("within about 30 s"),
        "{note}"
    );
    // Asked again (the next delivery), the merge is still the same one.
    assert_eq!(into_workspace(&store, &mirror, &root, agent), merge);

    // A report with the markers in: the judge sends it back unjudged.
    assert!(matches!(
        store.commit(&workspace, "markers").expect("commit"),
        Commit::Created(_)
    ));
    sync_d6_branch_to_mirror(&store, &mirror, agent);
    assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);
    let head = git(&[
        "--git-dir",
        &mirror_path,
        "rev-parse",
        &format!("refs/heads/{agent}"),
    ])
    .expect("head");
    let marked = store.conflict_markers(&main, &head).expect("markers");
    assert!(
        super::markers_note(store.has_pending_merge(agent), &marked).is_some(),
        "unresolved markers are not judged"
    );

    // The agent resolves them; that checkpoint records the merge.
    std::fs::write(
        root.join(agent).join("README.md"),
        "one\nTWO by the agent, on main\nthree\n",
    )
    .expect("resolve");
    let Commit::Created(resolved) = store.commit(&workspace, "resolved").expect("commit") else {
        panic!("the resolution is a commit");
    };
    sync_d6_branch_to_mirror(&store, &mirror, agent);
    assert_eq!(
        git(&[
            "--git-dir",
            &mirror_path,
            "rev-parse",
            &format!("{resolved}^2")
        ])
        .expect("second parent"),
        main,
        "main is the resolved checkpoint's second parent"
    );
    assert!(!store.has_pending_merge(agent));
    assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);
    assert!(
        store
            .conflict_markers(&main, resolved.as_str())
            .expect("markers")
            .is_empty()
    );
    assert_eq!(super::markers_note(false, &[]), None);

    // Judged again: it contains main, so it lands as a commit of its
    // tree on top of main, with the resolution as its second parent.
    let candidate = judged(&mirror, &source, agent).expect("no conflict now");
    assert_ne!(candidate, resolved.as_str(), "never the worker's commit");
    let rev = |reference: String| {
        git(&["--git-dir", &mirror_path, "rev-parse", &reference]).expect("rev-parse")
    };
    assert_eq!(
        rev(format!("{candidate}^1")),
        main,
        "main is the first parent"
    );
    assert_eq!(rev(format!("{candidate}^2")), resolved.as_str());
    assert_eq!(
        rev(format!("{candidate}^{{tree}}")),
        rev(format!("{resolved}^{{tree}}"))
    );
    git(&[
        "--git-dir",
        &mirror_path,
        "push",
        "-q",
        &source,
        &format!("{candidate}:refs/heads/main"),
    ])
    .expect("lands with one commit on top of main");
    assert_eq!(
        git(&["--git-dir", &source, "show", "main:README.md"]).expect("main's README"),
        "one\nTWO by the agent, on main\nthree"
    );
    store.unmount(&workspace).expect("unmount");
    let _ = std::fs::remove_dir_all(&base);
}

/// A conflict markers cannot show: nothing in the workspace changes but
/// main's version of each file, copied aside, and the note says what to
/// do with each one. Done as it says, the work lands.
#[test]
fn a_conflict_without_markers_is_explained_and_resolvable_without_git() {
    use crate::main_merge::{MAIN_COPIES, Merge, conflict_note, into_workspace};
    use crate::push::{Pushed, push_branch};
    use spawn_core::port::{Commit, WorkspaceStore};

    let (base, source, root, mirror, store) = world("conflict-unmarked");
    let agent = "agent_unmarked";
    // The agent deletes notes.txt and changes README.md; main changes
    // notes.txt and deletes README.md.
    let workspace = agent_with_work(&store, &mirror, &source, agent, |directory| {
        std::fs::remove_file(directory.join("notes.txt")).expect("delete");
        std::fs::write(directory.join("README.md"), "one\nmine\nthree\n").expect("write");
        std::fs::write(directory.join("work.txt"), "my work\n").expect("write");
    });
    let main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(clone.join("notes.txt"), "notes, revised\n").expect("write");
        std::fs::remove_file(clone.join("README.md")).expect("delete");
    });
    sync_mirror_main_to_d6(&store, &mirror);
    assert_eq!(judged(&mirror, &source, agent), None, "a conflict verdict");

    let merge = into_workspace(&store, &mirror, &root, agent);
    let Merge::Unmarked { files, copied } = &merge else {
        panic!("no markers can show this: {merge:?}");
    };
    assert_eq!(files, &["README.md".to_string(), "notes.txt".to_string()]);
    assert_eq!(copied, &["notes.txt".to_string()]);
    assert!(!store.has_pending_merge(agent));
    let directory = root.join(agent);
    assert_eq!(
        std::fs::read_to_string(directory.join(MAIN_COPIES).join("notes.txt")).expect("copy"),
        "notes, revised\n"
    );
    assert!(
        !directory.join("notes.txt").exists(),
        "the workspace is unchanged"
    );
    let note = conflict_note(&main, &merge);
    assert!(
        note.contains("cannot show")
            && note.contains(".spawn/main")
            && note.contains("make each of notes.txt exactly main's version")
            && note.contains("delete README.md"),
        "{note}"
    );

    // What the note says, done by hand: then it merges and lands.
    std::fs::copy(
        directory.join(MAIN_COPIES).join("notes.txt"),
        directory.join("notes.txt"),
    )
    .expect("copy main's version");
    std::fs::remove_file(directory.join("README.md")).expect("delete");
    assert!(matches!(
        store.commit(&workspace, "resolved").expect("commit"),
        Commit::Created(_)
    ));
    sync_d6_branch_to_mirror(&store, &mirror, agent);
    assert_eq!(push_branch(&mirror, &source, agent), Pushed::Done);
    assert!(
        judged(&mirror, &source, agent).is_some(),
        "the resolved work merges with main"
    );
    store.unmount(&workspace).expect("unmount");
    let _ = std::fs::remove_dir_all(&base);
}

/// A task delivered to a worker whose branch does not contain main gets
/// main first: a clean merge is a merge commit (the `base_merged`
/// checkpoint) and the brief names what changed; a conflicting one
/// leaves markers and the brief names the marked files. A worker with
/// no workspace on this host gets nothing.
#[test]
fn a_delivery_to_a_stale_branch_merges_main_first() {
    use crate::main_merge::{Merge, delivery_note, into_workspace};
    use crate::sources::test_git as git;
    use spawn_core::port::WorkspaceStore;

    let (base, source, root, mirror, store) = world("delivery-merge");
    let mirror_path = mirror.to_string_lossy().to_string();
    let clean = agent_with_work(&store, &mirror, &source, "agent_clean", |directory| {
        std::fs::write(directory.join("clean.txt"), "mine\n").expect("write");
    });
    let marked = agent_with_work(&store, &mirror, &source, "agent_marked", |directory| {
        std::fs::write(
            directory.join("README.md"),
            "one\nTWO by the agent\nthree\n",
        )
        .expect("write");
    });
    let main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(clone.join("README.md"), "one\nTWO on main\nthree\n").expect("write");
        std::fs::write(clone.join("added.txt"), "from main\n").expect("write");
    });
    sync_mirror_main_to_d6(&store, &mirror);

    let merge = into_workspace(&store, &mirror, &root, "agent_clean");
    sync_d6_branch_to_mirror(&store, &mirror, "agent_clean");
    let Merge::Merged { commit, files } = &merge else {
        panic!("a clean merge: {merge:?}");
    };
    assert_eq!(files, &["README.md".to_string(), "added.txt".to_string()]);
    assert_eq!(
        git(&[
            "--git-dir",
            &mirror_path,
            "rev-parse",
            "refs/heads/agent_clean"
        ])
        .expect("head"),
        *commit
    );
    assert_eq!(
        git(&[
            "--git-dir",
            &mirror_path,
            "rev-parse",
            &format!("{commit}^2")
        ])
        .expect("second parent"),
        main
    );
    assert!(root.join("agent_clean").join("added.txt").exists());
    let note = delivery_note(&merge, &[]).expect("the brief says so");
    assert!(
        note.contains("added.txt") && note.contains("without a conflict"),
        "{note}"
    );
    assert_eq!(
        into_workspace(&store, &mirror, &root, "agent_clean"),
        Merge::Current,
        "a branch that contains main is left alone"
    );
    // The merge is read back from the branch: a record whose append
    // failed is written at the next merge (causality audit #8).
    assert_eq!(
        crate::main_merge::head_merge(&mirror, "agent_clean"),
        Some(merge.clone())
    );
    assert_eq!(
        crate::main_merge::head_merge(&mirror, "agent_marked"),
        None,
        "a checkpoint is no merge"
    );
    assert_eq!(delivery_note(&Merge::Current, &[]), None);
    // The first delivery was refused before typing (a pane not ready);
    // its retry finds main already in, and still tells what the
    // recorded merge changed (causality audit #7).
    let note = delivery_note(&Merge::Current, &["added.txt".to_string()])
        .expect("the retry's brief says so");
    assert!(
        note.contains("added.txt") && note.contains("without a conflict"),
        "{note}"
    );

    let merge = into_workspace(&store, &mirror, &root, "agent_marked");
    assert_eq!(
        merge,
        Merge::Marked {
            files: vec!["README.md".to_string()]
        }
    );
    assert!(store.has_pending_merge("agent_marked"));
    let note = delivery_note(&merge, &[]).expect("the brief says so");
    assert!(
        note.contains("README.md") && note.contains("conflict markers"),
        "{note}"
    );

    assert_eq!(
        into_workspace(&store, &mirror, &root, "agent_elsewhere"),
        Merge::NotMounted
    );
    store.unmount(&clean).expect("unmount");
    store.unmount(&marked).expect("unmount");
    let _ = std::fs::remove_dir_all(&base);
}

/// History c1 <- c2 <- c3, and d2 forked from c1: `contains(a, b)` when
/// `a` is reachable from `b`.
fn history(ancestor: &str, commit: &str) -> bool {
    let parents = |commit: &str| match commit {
        "c2" | "d2" => Some("c1"),
        "c3" => Some("c2"),
        _ => None,
    };
    let mut at = Some(commit);
    while let Some(current) = at {
        if current == ancestor {
            return true;
        }
        at = parents(current);
    }
    false
}

#[test]
fn a_push_at_the_checkpoint_or_past_it_is_judged() {
    assert_eq!(
        freshness(Some("c2"), Some("c2"), history),
        Freshness::Fresh("c2".to_string()),
        "equal"
    );
    assert_eq!(
        freshness(Some("c2"), Some("c3"), history),
        Freshness::Fresh("c3".to_string()),
        "descendant"
    );
    assert_eq!(
        freshness(None, Some("c1"), history),
        Freshness::Fresh("c1".to_string()),
        "no checkpoint to compare with"
    );
}

#[test]
fn a_push_that_lags_the_checkpoint_is_stale() {
    let behind = freshness(Some("c2"), Some("c1"), history);
    assert!(
        matches!(&behind, Freshness::Stale(reason) if reason.contains("behind")),
        "{behind:?}"
    );
    let diverged = freshness(Some("c2"), Some("d2"), history);
    assert!(
        matches!(&diverged, Freshness::Stale(reason)
            if reason == "the pushed branch (d2) does not contain the latest checkpoint (c2)"),
        "{diverged:?}"
    );
    let unknown = freshness(Some("elsewhere"), Some("c3"), history);
    assert!(
        matches!(unknown, Freshness::Stale(_)),
        "a checkpoint the mirror lacks"
    );
    let absent = freshness(Some("c2"), None, history);
    assert!(
        matches!(&absent, Freshness::Stale(reason) if reason.contains("no spawn/<agent>")),
        "{absent:?}"
    );
}

#[test]
fn a_report_is_judged_against_its_own_checkpoint() {
    assert_eq!(
        report_freshness(Some("c2"), Some("c2"), Some("c2"), history),
        Freshness::Fresh("c2".to_string()),
        "equal"
    );
    assert_eq!(
        report_freshness(Some("c2"), Some("c2"), Some("c3"), history),
        Freshness::Fresh("c3".to_string()),
        "descendant"
    );
    let behind = report_freshness(Some("c2"), None, Some("c1"), history);
    assert!(
        matches!(&behind, Freshness::Stale(reason)
            if reason.contains("behind the report's checkpoint")),
        "the base pushed at the mount, with no checkpoint recorded: {behind:?}"
    );
    let diverged = report_freshness(Some("c2"), Some("c2"), Some("d2"), history);
    assert!(
        matches!(&diverged, Freshness::Stale(reason)
            if reason.contains("does not contain the report's checkpoint")),
        "{diverged:?}"
    );
    let absent = report_freshness(Some("c2"), None, None, history);
    assert!(
        matches!(&absent, Freshness::Stale(reason) if reason.contains("no spawn/<agent>")),
        "no pushed branch: {absent:?}"
    );
    // Past the report's checkpoint but behind a later one: the latest
    // checkpoint still rules.
    let lagging = report_freshness(Some("c1"), Some("c3"), Some("c2"), history);
    assert!(
        matches!(&lagging, Freshness::Stale(reason) if reason.contains("behind")),
        "{lagging:?}"
    );
    // A report that names no commit is judged as before.
    assert_eq!(
        report_freshness(None, None, Some("c1"), history),
        Freshness::Fresh("c1".to_string())
    );
    assert_eq!(
        report_freshness(None, None, None, history),
        Freshness::Nothing
    );
}

#[test]
fn no_checkpoint_and_no_pushed_branch_is_nothing_to_land() {
    assert_eq!(freshness(None, None, history), Freshness::Nothing);
}

/// A scratch repository for the semantic-conflict tests: main M0 with
/// `struct.txt` naming `a b`; a work branch from M0 whose head adds
/// `use.txt` naming `uses`; main then moves to M1 (`struct.txt` names
/// `a b c`, subject `Add field c (objective 1, task 36)`). With
/// `head_on_main`, the work branch starts from M1 instead (its head
/// contains main). `(base, mirror, m0, m1, head)`.
fn semantic_world(
    tag: &str,
    uses: &str,
    head_on_main: bool,
) -> (std::path::PathBuf, String, String, String, String) {
    let git = crate::sources::test_git;
    let base = std::env::temp_dir().join(format!("spawn-semantic-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("struct.txt"), "a b\n").expect("write");
    commit_in(&seed_path, "base: Facts {a, b}");
    let m0 = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("m0");
    let work = |from: &str| {
        git(&["-C", &seed_path, "checkout", "-qb", "work", from]).expect("branch");
        std::fs::write(seed.join("use.txt"), format!("{uses}\n")).expect("write");
        commit_in(&seed_path, "spawn checkpoint exec_1");
        let head = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("head");
        git(&["-C", &seed_path, "checkout", "-q", "main"]).expect("main");
        head
    };
    let early = (!head_on_main).then(|| work(&m0));
    std::fs::write(seed.join("struct.txt"), "a b c\n").expect("write");
    commit_in(&seed_path, "Add field c (objective 1, task 36)");
    let m1 = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("m1");
    let head = early.unwrap_or_else(|| work(&m1));
    (base, format!("{seed_path}/.git"), m0, m1, head)
}

/// A fake gate that "builds" a tree: `use.txt`, when there, must name
/// what `struct.txt` names, or it rejects with `candidate tests do not
/// build` and a compiler line. It notes `<base> <candidate>` per run in
/// `<base>/judged`. With `abort_alone`, a candidate that is not a merge
/// (a head judged alone) gets no verdict.
fn semantic_gate(base: &std::path::Path, abort_alone: bool) -> std::path::PathBuf {
    let judged = base.join("judged");
    let abort = if abort_alone {
        "git --git-dir=\"$1\" rev-parse -q --verify \"$3^2\" >/dev/null || { echo 'dies'; exit 3; }\n"
    } else {
        ""
    };
    let script = format!(
        "echo \"$2 $3\" >>'{}'\n{abort}\
             s=$(git --git-dir=\"$1\" show \"$3:struct.txt\")\n\
             u=$(git --git-dir=\"$1\" show \"$3:use.txt\" 2>/dev/null) || u=$s\n\
             if [ \"$s\" = \"$u\" ]; then\n\
               printf '{{\"verdict\":\"accepted\"}}\\n' >\"$SPAWN_GATE_VERDICT\"\n\
               echo '{{\"verdict\":\"accepted\"}}'\n\
             else\n\
               echo 'error[E0063]: missing field `c` in initializer of `Facts`'\n\
               printf '{{\"verdict\":\"rejected\",\"reason\":\"candidate tests do not build\"}}\\n' >\"$SPAWN_GATE_VERDICT\"\n\
               echo '{{\"verdict\":\"rejected\",\"reason\":\"candidate tests do not build\"}}'\n\
             fi\n",
        judged.display()
    );
    let path = base.join("gate.sh");
    std::fs::write(&path, script).expect("gate");
    path
}

/// The runs the semantic gate noted: `(base, candidate)`.
fn semantic_runs(base: &std::path::Path) -> Vec<(String, String)> {
    std::fs::read_to_string(base.join("judged"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            line.split_once(' ')
                .map(|(a, b)| (a.to_string(), b.to_string()))
        })
        .collect()
}

/// Judge the landing of `head` on `main` with the semantic gate, as
/// `judge_pushed` does once the merge is rejected: the rejected merge's
/// verdict (it must be a rejection), the landing candidate and what
/// [`super::rejection`] makes of it.
fn judge_semantic(
    base: &std::path::Path,
    mirror: &str,
    main: &str,
    head: &str,
    abort_alone: bool,
) -> (String, super::Rejection) {
    let gate_path = semantic_gate(base, abort_alone);
    let scenarios = base.join("scenarios");
    std::fs::create_dir_all(&scenarios).expect("scenarios");
    let env: Vec<(String, String)> = std::env::var("PATH")
        .map(|path| vec![("PATH".to_string(), path)])
        .unwrap_or_default();
    let run_gate = |against: &str, judged: &str| {
        let default_load = crate::config::GateLoadEnv::default();
        crate::gate::judge(
            &gate_path,
            std::path::Path::new(mirror),
            against,
            judged,
            &scenarios,
            None,
            &env,
            std::time::Duration::from_mins(1),
            &default_load,
        )
    };
    let candidate = super::landing_candidate(mirror, main, head, "Work (task 48)\n")
        .expect("a candidate")
        .expect("a clean merge");
    let merged = run_gate(main, &candidate).expect("a verdict on the merge");
    assert!(
        !merged.accepted,
        "the merge fails the gate: {}",
        merged.output
    );
    let rejection =
        super::rejection(mirror, main, &candidate, head, &merged, &run_gate).expect("judged");
    (candidate, rejection)
}

/// Objective 16: a head right on its own base, broken only by what
/// landed on main beside it, is `incompatible`: sent back with the
/// gate's output and main's commits, judged by the head's own verdict
/// against its merge-base with main.
#[test]
fn a_rejected_merge_whose_head_passes_alone_is_incompatible() {
    let (base, mirror, m0, m1, head) = semantic_world("incompatible", "a b", false);
    let (candidate, rejection) = judge_semantic(&base, &mirror, &m1, &head, false);
    let super::Rejection::Record(verdict, record) = rejection else {
        panic!("a record: {rejection:?}");
    };
    assert_eq!(verdict, "incompatible", "{record}");
    assert_eq!(record["candidate"], candidate.as_str());
    assert_eq!(record["head"], head.as_str());
    assert_eq!(record["head_base"], m0.as_str());
    assert_eq!(record["head_verdict"], "accepted");
    assert_eq!(record["main_commits"], json!([m1]));
    assert_eq!(record["reason"], "candidate tests do not build");
    assert!(
        record["log"]
            .as_str()
            .is_some_and(|log| log.contains("missing field `c`")),
        "{record}"
    );
    let note = record["note"].as_str().expect("a note");
    let first = note.lines().next().unwrap_or_default();
    assert!(
        first.contains("missing field `c` in initializer of `Facts`") && first.contains(&m1[..12]),
        "the first line says it all: {first}"
    );
    for wanted in [
        "error[E0063]: missing field `c` in initializer of `Facts`",
        &m1[..12],
        "Add field c (objective 1, task 36)",
        "passes the gate on its own base",
        "Main is merged into your workspace with this revision",
    ] {
        assert!(note.contains(wanted), "{wanted:?} in {note}");
    }
    assert_eq!(
        semantic_runs(&base),
        vec![(m1.clone(), candidate), (m0, head)],
        "the merge against main, then the head alone against its base"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The head fails the gate on its own base too: a rejection, counted,
/// that names the head's verdict.
#[test]
fn a_rejected_merge_whose_head_fails_alone_is_rejected() {
    let (base, mirror, m0, m1, head) = semantic_world("head-fails", "a b z", false);
    let (candidate, rejection) = judge_semantic(&base, &mirror, &m1, &head, false);
    let super::Rejection::Record(verdict, record) = rejection else {
        panic!("a record: {rejection:?}");
    };
    assert_eq!(verdict, "rejected", "{record}");
    assert_eq!(record["head"], head.as_str());
    assert_eq!(record["head_base"], m0.as_str());
    assert_eq!(record["head_verdict"], "rejected");
    assert_eq!(record["candidate"], candidate.as_str());
    assert!(
        record["note"]
            .as_str()
            .is_some_and(|note| note.starts_with("The gate rejected this work")),
        "{record}"
    );
    assert_eq!(semantic_runs(&base).len(), 2, "the head was judged alone");
    let _ = std::fs::remove_dir_all(&base);
}

/// A head that contains main is what the gate judged: a rejection of
/// the candidate is a rejection, with no second run.
#[test]
fn a_rejected_candidate_whose_head_contains_main_is_rejected_without_a_second_run() {
    let (base, mirror, _m0, m1, head) = semantic_world("head-on-main", "a b", true);
    let (candidate, rejection) = judge_semantic(&base, &mirror, &m1, &head, false);
    let super::Rejection::Record(verdict, record) = rejection else {
        panic!("a record: {rejection:?}");
    };
    assert_eq!(verdict, "rejected", "{record}");
    assert!(record.get("head_verdict").is_none(), "{record}");
    assert!(record.get("head").is_none(), "{record}");
    assert_eq!(semantic_runs(&base), vec![(m1, candidate)], "one run");
    let _ = std::fs::remove_dir_all(&base);
}

/// The head's own run gives no verdict: an abort naming the head, never
/// `incompatible` on no evidence.
#[test]
fn a_head_run_without_a_verdict_is_aborted() {
    let (base, mirror, m0, m1, head) = semantic_world("head-aborts", "a b", false);
    let (candidate, rejection) = judge_semantic(&base, &mirror, &m1, &head, true);
    let super::Rejection::Record(verdict, record) = rejection else {
        panic!("a record: {rejection:?}");
    };
    assert_eq!(verdict, "aborted", "{record}");
    assert_eq!(record["head"], head.as_str());
    assert_eq!(record["head_base"], m0.as_str());
    assert_eq!(record["candidate"], candidate.as_str());
    assert!(record.get("head_verdict").is_none(), "{record}");
    assert!(
        record["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains(&head) && reason.contains("gate failed")),
        "{record}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The note lists at most [`super::NOTE_COMMITS`] of main's commits and
/// says how many more there are.
#[test]
fn an_incompatible_note_bounds_the_commits_it_lists() {
    let commits: Vec<(String, String)> = (0..super::NOTE_COMMITS + 3)
        .map(|n| {
            (
                format!("{n:012x}{}", "a".repeat(28)),
                format!("landing {n}"),
            )
        })
        .collect();
    let note = super::incompatible_note(
        "candidate tests do not build",
        "error: x\n",
        &"b".repeat(40),
        &"c".repeat(40),
        &commits,
    );
    assert!(note.contains("landing 0\n"), "{note}");
    let first = note.lines().next().unwrap_or_default();
    assert!(first.contains(&format!("{:012x}", 4)), "{first}");
    assert!(!first.contains(&format!("{:012x}", 5)), "{first}");
    assert!(
        first.contains("38 more") && first.ends_with(": error: x"),
        "{first}"
    );
    assert!(
        !note.contains(&format!("landing {}\n", super::NOTE_COMMITS)),
        "{note}"
    );
    assert!(note.contains("and 3 more"), "{note}");
    assert!(note.ends_with("error: x\n"), "{note}");
}

#[test]
fn unresolved_markers_send_work_back_before_the_gate() {
    assert_eq!(markers_note(false, &[]), None);
    let note = markers_note(false, &["README.md".to_string()]).expect("a note");
    assert!(
        note.contains("README.md") && note.contains("do not rewrite"),
        "{note}"
    );
    let note = markers_note(true, &[]).expect("a pending merge is enough");
    assert!(note.contains("the files the merge listed"), "{note}");
}

#[test]
fn an_empty_gate_base_is_a_parameter_error_not_a_stale_retry() {
    let root = std::env::temp_dir().join(format!("spawn-empty-base-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let path = seed.to_string_lossy().to_string();
    crate::sources::test_git(&["init", "-q", "--initial-branch=main", &path]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    commit_in(&path, "base");
    for base in ["", " ", "\t", "\n"] {
        let error = super::main_moved(&path, base)
            .expect_err("an empty base must not be compared with a source head");
        assert!(error.contains("base revision"), "base={base:?}: {error}");
        assert!(error.contains("empty"), "base={base:?}: {error}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_gate_without_a_believable_verdict_is_recorded_as_an_abort_with_its_log() {
    let record = aborted(&GateFailure::Aborted {
        reason: "the gate ended with signal: 9 (SIGKILL)".to_string(),
        log: "{\"verdict\":\"accepted\"}\n".to_string(),
    });
    assert!(
        record["reason"]
            .as_str()
            .is_some_and(|r| r.contains("SIGKILL"))
    );
    assert!(
        record["log"]
            .as_str()
            .is_some_and(|l| l.contains("accepted"))
    );
    assert!(
        record.get("verdict").is_none(),
        "the caller records it as aborted"
    );
    assert!(
        aborted(&GateFailure::Timeout)["reason"]
            .as_str()
            .is_some_and(|r| r.contains("wall clock"))
    );
    let empty_candidate = aborted(&GateFailure::Parameter(
        "gate candidate revision is empty or whitespace".to_string(),
    ));
    assert_eq!(
        empty_candidate["reason"],
        "the gate failed: gate candidate revision is empty or whitespace"
    );
    assert!(empty_candidate.get("log").is_none());
    assert_eq!(empty_candidate["evidence"], "parameter_error");
}

fn mission(rejections: u32, aborts: u32, floor: u32) -> Mission {
    serde_json::from_value(json!({
        "id": 1, "gate": "/g", "accept": "review",
        "gate_rejections": rejections, "gate_aborts": aborts, "scenario_floor": floor,
    }))
    .expect("a mission")
}

#[test]
fn aborts_halt_and_rejections_never_do_and_the_scenario_floor_holds() {
    assert_eq!(halt_reason(&mission(2, 2, 7), 7), None);
    assert!(halt_reason(&mission(0, 3, 0), 7).is_some_and(|r| r.contains("aborts")));
    assert!(halt_reason(&mission(0, 0, 7), 6).is_some_and(|r| r.contains("fell")));
    assert_eq!(halt_reason(&mission(0, 0, 0), 0), None, "no floor yet");
    // No run of rejections halts: not one objective's, not a mixed run's,
    // not a plain mission's. A rejection is its task's.
    assert_eq!(halt_reason(&mission(9, 0, 0), 7), None, "one task's");
    let mut one = mission(9, 0, 0);
    one.gate_rejection_objective = Some(19);
    assert_eq!(halt_reason(&one, 7), None, "one objective's");
    one.objectives = Some(json!({"backlog": "/b", "resident": "r"}));
    assert_eq!(halt_reason(&one, 7), None, "objective 19 yields instead");
}

/// A halt on the floor names the scenarios the gating that set the
/// floor saw and the directory no longer holds, sorted; nothing without
/// that gating's names.
#[test]
fn a_halt_on_the_floor_names_the_scenarios_gone() {
    let names = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
    let mut floor = mission(0, 0, 5);
    assert_eq!(floor_gone(&floor, &names(&["a.sh"])), None, "no names");
    floor.scenario_names = Some(names(&["e.sh", "a.sh", "c.sh", "b.sh", "d.sh"]));
    assert_eq!(
        floor_gone(&floor, &names(&["a.sh", "b.sh", "f.sh"])),
        Some(names(&["c.sh", "d.sh", "e.sh"]))
    );
    assert_eq!(
        floor_reason(&floor, 3).as_deref(),
        Some("the scenarios fell from 5 to 3")
    );
    assert_eq!(floor_reason(&floor, 5), None);
    assert_eq!(
        floor_reason(&mission(3, 0, 5), 3),
        floor_reason(&floor, 3),
        "the same words; rejections are not the halt's"
    );
    assert!(halt_reason(&mission(3, 0, 5), 3).is_some_and(|r| r.contains("fell")));
}

/// The scenario names are the directory's `*.sh` files, sorted; a
/// directory that does not exist holds none.
#[test]
fn the_scenario_names_are_the_gate_directorys_scripts() {
    let base = std::env::temp_dir().join(format!(
        "spawn-scenario-names-{}-{}",
        std::process::id(),
        super::now_ms()
    ));
    std::fs::create_dir_all(base.join("nested.sh")).expect("dir");
    for name in ["b.sh", "a.sh", "notes.md", "c.sh.bak"] {
        std::fs::write(base.join(name), "").expect("file");
    }
    let names = crate::gate::scenario_names(&base).expect("names");
    assert_eq!(names, ["a.sh", "b.sh", "nested.sh"]);
    assert!(
        crate::gate::scenario_names(&base.join("missing"))
            .expect("none")
            .is_empty()
    );
    std::fs::remove_dir_all(&base).expect("clean");
}

const MINUTE: i64 = 60_000;

#[test]
fn no_room_backs_off_doubling_to_a_cap() {
    let minutes: Vec<u64> = (0..=6)
        .map(|waits| room_backoff(waits).as_secs() / 60)
        .collect();
    assert_eq!(minutes, [0, 5, 10, 20, 40, 40, 40]);
    assert_eq!(room_backoff(u32::MAX).as_secs(), 40 * 60, "no overflow");
}

#[test]
fn the_gate_waits_out_its_backoff_from_the_recorded_no_room() {
    let mut waiting = mission(0, 0, 0);
    assert_eq!(
        room_wait(&waiting, 4, 0),
        None,
        "no run of no_room: judge now"
    );
    waiting.gate_room_task = Some(4);
    waiting.gate_room_since_ms = Some(100 * MINUTE);
    waiting.gate_room_last_ms = Some(110 * MINUTE);
    waiting.gate_room_waits = 2;
    assert_eq!(
        room_wait(&waiting, 4, 112 * MINUTE).map(|wait| wait.as_secs()),
        Some(8 * 60)
    );
    assert_eq!(room_wait(&waiting, 4, 120 * MINUTE), None, "backoff over");
    assert_eq!(
        room_wait(&waiting, 5, 112 * MINUTE),
        None,
        "another task does not inherit the backoff"
    );
}

#[test]
fn no_room_names_the_reason_and_the_free_space_and_escalates_once_after_two_hours() {
    let mut waiting = mission(0, 2, 0);
    let first = no_room(
        &waiting,
        4,
        &disk_short(3 * 1_048_576 + 104_858, 10, "/data/tmp"),
        "log",
        0,
    );
    assert_eq!(
        first["reason"],
        "no room to judge now: 3.1 GiB free in /data/tmp (TMPDIR), under \
             SPAWN_GATE_MIN_FREE_GB=10; not a verdict, judged again later"
    );
    assert_eq!(first["free_kb"], 3 * 1_048_576 + 104_858);
    assert_eq!(first["tmpdir"], "/data/tmp");
    assert_eq!(first["min_gb"], 10);
    assert_eq!(first["escalate"], false, "the first of a run");
    waiting.gate_room_task = Some(4);
    waiting.gate_room_since_ms = Some(0);
    let at = |mission: &Mission, minutes: i64| {
        no_room(mission, 4, &disk_short(1, 10, "/t"), "", minutes * MINUTE)["escalate"].clone()
    };
    assert_eq!(
        no_room(&waiting, 5, &disk_short(1, 10, "/t"), "", 500 * MINUTE)["escalate"],
        false,
        "a later task's first no_room starts its own run"
    );
    assert_eq!(
        at(&waiting, 120),
        false,
        "two hours exactly is not more than two"
    );
    assert_eq!(at(&waiting, 121), true);
    waiting.gate_room_escalated = true;
    assert_eq!(at(&waiting, 500), false, "told once per run");
    // And it never counts toward the halt the mission already nears.
    assert_eq!(halt_reason(&waiting, 0), None);
}

/// Objective 018: every `no_room` names its check, what it measured and
/// the threshold, in its fields and in its reason; a disk one keeps the
/// fields and wording it had; the database's names the server, never
/// the URL; and escalation is the run's, whatever the check.
#[test]
fn a_no_room_names_its_check_measure_and_threshold() {
    let waiting = mission(0, 0, 0);
    let disk = no_room(
        &waiting,
        4,
        &disk_short(3 * 1_048_576, 10, "/data/tmp"),
        "log",
        0,
    );
    assert_eq!(
        (&disk["check"], &disk["measured"], &disk["threshold"]),
        (
            &json!("disk"),
            &json!(3 * 1_048_576),
            &json!(10 * 1_048_576)
        )
    );
    assert_eq!(
        (&disk["free_kb"], &disk["min_gb"], &disk["tmpdir"]),
        (&json!(3 * 1_048_576), &json!(10), &json!("/data/tmp"))
    );

    let memory = short_of_room(
        &waiting,
        4,
        &Shortfall::Memory {
            available_mb: 1500,
            min_mb: 2048,
        },
        "memory: 1500 MiB available\n",
        0,
    );
    assert_eq!(
        memory["reason"],
        "no room to judge now: the host's memory has 1500 MiB available (MemAvailable), \
             under SPAWN_GATE_MIN_FREE_MEMORY_MB=2048; not a verdict, judged again later"
    );
    assert_eq!(
        (&memory["check"], &memory["measured"], &memory["threshold"]),
        (&json!("memory"), &json!(1500), &json!(2048))
    );
    assert_eq!(memory["log"], "memory: 1500 MiB available\n");
    assert_eq!(memory["escalate"], false);
    assert!(memory.get("free_kb").is_none() && memory.get("tmpdir").is_none());

    let error = "ERROR: could not resize shared memory segment \"/PostgreSQL.2\" to 8388608 \
                     bytes: No space left on device (53100)";
    let database = Shortfall::Database {
        server: "/var/run/test-pg:5433/spawn_test".to_string(),
        probe: "a parallel query within 10 s".to_string(),
        error: error.to_string(),
    };
    let record = short_of_room(&waiting, 4, &database, "", 0);
    assert_eq!(
        (&record["check"], &record["measured"], &record["threshold"]),
        (
            &json!("database"),
            &json!(error),
            &json!("a parallel query within 10 s")
        )
    );
    assert_eq!(record["server"], "/var/run/test-pg:5433/spawn_test");
    let reason = record["reason"].as_str().expect("a reason");
    assert!(
        reason.starts_with(
            "no room to judge now: the test database (/var/run/test-pg:5433/spawn_test) \
                 failed the probe \"a parallel query within 10 s\": ERROR: could not resize"
        ) && reason.ends_with("not a verdict, judged again later"),
        "{reason}"
    );

    // A scenario run that gave up waiting for a host scenario slot is
    // the host's capacity too: the wait and the budget, the gate's own
    // fact, and no disk or database fields.
    let slot = short_of_room(
        &waiting,
        4,
        &Shortfall::Slot {
            waited_ms: 1_800_000,
            budget: 2,
        },
        "waited 30.0 min for a host scenario slot (all 2 taken)\n",
        0,
    );
    assert_eq!(
        (&slot["check"], &slot["measured"], &slot["threshold"]),
        (&json!("host scenario slot"), &json!(1_800_000), &json!(2))
    );
    assert_eq!(
        slot["reason"],
        "no room to judge now: a scenario run waited 30.0 min for a host scenario slot \
             (SPAWN_GATE_HOST_JOBS=2 in all, shared by every gate on this host); not a verdict, \
             judged again later"
    );
    assert_eq!(
        slot["log"],
        "waited 30.0 min for a host scenario slot (all 2 taken)\n"
    );
    assert!(slot.get("free_kb").is_none() && slot.get("server").is_none());

    // Two hours into the task's run: the first record escalates,
    // whichever check fell short.
    let mut long = mission(0, 0, 0);
    long.gate_room_task = Some(4);
    long.gate_room_since_ms = Some(0);
    assert_eq!(
        short_of_room(&long, 4, &database, "", 121 * MINUTE)["escalate"],
        true
    );
}

#[test]
fn a_gate_without_the_test_database_does_not_wait_for_one_that_has_it() {
    // One shared-server gate allowed: a second one waits, a gate that gets
    // no test database never does, however many share the server.
    assert!(!waits_for_gate(true, 0, 1));
    assert!(waits_for_gate(true, 1, 1));
    assert!(!waits_for_gate(false, 1, 1));
    assert!(!waits_for_gate(false, 8, 1));
    assert!(!waits_for_gate(true, 2, 3));
}

/// The gates that can run at once, which the default jobs divide the
/// cores among: one per source, those on the shared test server within
/// `--gates`.
#[test]
fn gates_at_once_are_one_per_source_within_the_shared_cap() {
    let of = |pairs: &[(&str, bool)], gates| {
        gates_at_once(
            pairs
                .iter()
                .map(|(source, shares)| ((*source).to_string(), *shares)),
            gates,
        )
    };
    // Spawn (shared server) and Supply PA (no test database, two missions).
    assert_eq!(
        of(&[("spawn", true), ("supply", false), ("supply", false)], 1),
        2
    );
    assert_eq!(of(&[("a", true), ("b", true)], 1), 1);
    assert_eq!(of(&[("a", true), ("b", true)], 2), 2);
    assert_eq!(
        of(&[("a", true), ("a", false)], 1),
        1,
        "one gate per source"
    );
    assert_eq!(of(&[], 1), 1);
}

#[test]
fn the_owner_marks_a_mission_whose_gate_needs_no_test_database() {
    let dir = std::env::temp_dir().join(format!("spawn-no-test-db-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    assert!(
        needs_test_database(&dir),
        "the default is the shared server"
    );
    std::fs::write(dir.join(NO_TEST_DATABASE), "").expect("the marker");
    assert!(!needs_test_database(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_gate_without_the_test_database_gets_no_server_of_its_own_either() {
    for name in [
        "SPAWN_TEST_DATABASE_URL",
        "SPAWN_GATE_PG_IMAGE",
        "SPAWN_GATE_PG_BIN",
    ] {
        assert!(withheld_without_test_database(name), "{name}");
    }
    for name in [
        "PATH",
        "TMPDIR",
        "SPAWN_GATE_JOBS",
        "SPAWN_GATE_MIN_FREE_GB",
    ] {
        assert!(!withheld_without_test_database(name), "{name}");
    }
}

#[test]
fn the_gate_wall_clock_is_a_setting_with_a_default() {
    let minutes = |text: Option<&str>| wall_clock_minutes(text).as_secs() / 60;
    assert_eq!(minutes(None), 120);
    assert_eq!(minutes(Some("90")), 90);
    assert_eq!(minutes(Some(" 240 ")), 240);
    // Nothing that is not a whole number of minutes from 1 up is taken.
    for bad in ["", "0", "-5", "1.5", "two hours"] {
        assert_eq!(minutes(Some(bad)), 120, "{bad:?}");
    }
}

#[test]
fn a_budget_bounds_minutes_and_tool_calls() {
    let budget = json!({"minutes": 45, "tool_calls": 60});
    assert_eq!(over_budget(&budget, 44 * 60_000, 60), None);
    assert!(over_budget(&budget, 46 * 60_000, 0).is_some());
    assert!(over_budget(&budget, 0, 61).is_some());
    assert_eq!(over_budget(&json!({}), i64::MAX, i64::MAX), None);
}

const MIN: i64 = 60_000;
const GAP: i64 = 5 * MIN;

/// A session event at `at_ms` (its id follows its time), with a tool or
/// job id when it has one.
fn event(id: i64, at_ms: i64, name: &str, key: Option<&str>) -> spawn_postgres::ActivityEvent {
    spawn_postgres::ActivityEvent {
        id,
        at_ms,
        name: name.to_string(),
        key: key.map(str::to_string),
    }
}

/// Steady work from `from_ms` to `to_ms`: a tool call every 30 s.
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

/// 2026-11-07 23:05:46: the fleet stopped 17:55-23:05, and the
/// integrator's first pass after the restart aborted task 159 (a
/// 90-minute budget, 13 minutes of work before the stop) and task 113
/// (240 minutes; it stopped inside a tool call that never ended). The
/// wall clock (main's rule) aborts both; their active time aborts
/// neither.
#[test]
fn a_fleet_stopped_for_five_hours_puts_no_task_over_its_budget() {
    let delivered = 1_794_044_765_209;
    let first_pass = 1_794_063_946_655;
    let mut events = steady(delivered + 10_000, delivered + 13 * MIN, 1);
    assert!(over_budget(&json!({"minutes": 90}), first_pass - delivered, 0).is_some());
    let active = active_ms(delivered, first_pass, &events, GAP, never_asked).expect("active");
    assert!(active < 13 * MIN + 2 * GAP, "{active}");
    assert_eq!(over_budget(&json!({"minutes": 90}), active, 0), None);

    // Task 113: a tool started before the stop never ends; the restart's
    // first event comes five hours later.
    let last = events.last().expect("events").clone();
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
    let active = active_ms(delivered, first_pass, &events, GAP, never_asked).expect("active");
    assert!(active < 13 * MIN + 3 * GAP, "{active}");
    assert_eq!(over_budget(&json!({"minutes": 240}), active, 0), None);
}

/// No silence of any length adds more than the cap: an outage alone
/// puts nothing over budget, at delivery, between events, or up to now.
#[test]
fn an_outage_of_any_length_adds_at_most_the_cap() {
    let day = 24 * 60 * MIN;
    assert_eq!(active_ms(0, 30 * day, &[], GAP, never_asked), Ok(GAP));
    let events = [
        event(1, 30 * day, "tool.started", Some("a")),
        event(2, 60 * day, "tool.completed", Some("b")),
    ];
    assert_eq!(
        active_ms(0, 90 * day, &events, GAP, never_asked),
        Ok(3 * GAP)
    );
    // A clock that steps back counts nothing.
    let back = [
        event(1, 10 * MIN, "tool.started", Some("a")),
        event(2, MIN, "turn.stopped", None),
    ];
    assert_eq!(active_ms(0, MIN, &back, GAP, never_asked), Ok(GAP));
}

/// A model API outage (rev-e on 988c85d): Claude Code retries behind a
/// busy pane for 30 minutes and the turn fails; the dispatcher nudges
/// three times an hour and each nudged turn fails too. The readings are
/// not in `events` (the store leaves them out); the failed turns and the
/// commands count nothing, so two hours of it add nothing, and the
/// model's first progress afterwards adds one cap.
#[test]
fn a_model_api_outage_counts_nothing_but_one_cap() {
    let mut events = steady(0, 10 * MIN, 1);
    let mut id = 1_000;
    let mut at = 10 * MIN;
    let mut next = |name: &str, step: i64| {
        id += 1;
        at += step;
        event(id, at, name, None)
    };
    events.push(next("turn.failed", 30 * MIN));
    for _ in 0..6 {
        events.push(next("command.accepted", 20 * MIN));
        events.push(next("command.step", 1_000));
        events.push(next("command.finished", 1_000));
        events.push(next("turn.failed", 9 * MIN));
    }
    let outage_end = events.last().expect("events").at_ms;
    let before = active_ms(0, outage_end, &events, GAP, never_asked).expect("active");
    assert_eq!(before, 10 * MIN + 5_000, "the outage itself counts nothing");
    // A nudge's prompt arriving is no progress: the worker waited for it.
    events.push(next("message.received", 12 * MIN));
    let last = |events: &[spawn_postgres::ActivityEvent]| events.last().expect("events").at_ms;
    let prompted = active_ms(0, last(&events), &events, GAP, never_asked).expect("active");
    assert_eq!(prompted, before, "a prompt arriving counts nothing");
    events.push(next("tool.started", 2 * MIN));
    let after = active_ms(0, last(&events), &events, GAP, never_asked).expect("active");
    assert_eq!(
        after,
        before + 2 * MIN,
        "the model's first progress counts the gap before it, at most a cap"
    );
    assert!(over_budget(&json!({"minutes": 20}), after, 0).is_none());
}

/// The fleet's restart after a stop: the gap ends in the restart's
/// command, which counts nothing, then work goes on and counts.
#[test]
fn a_restart_counts_nothing_for_the_stop() {
    let mut events = steady(0, 5 * MIN, 1);
    let stop = events.last().expect("events").at_ms;
    events.push(event(500, stop + 300 * MIN, "command.accepted", None));
    events.push(event(
        501,
        stop + 300 * MIN + 2_000,
        "session.native_started",
        None,
    ));
    events.extend(steady(stop + 301 * MIN, stop + 311 * MIN, 600));
    let active = active_ms(0, stop + 311 * MIN, &events, GAP, never_asked).expect("active");
    // Five minutes before, ten after, and the first tool call after the
    // engine's start: about a minute.
    assert!(active < 17 * MIN, "{active}");
    assert!(active > 15 * MIN, "{active}");
}

#[test]
fn steady_work_runs_past_the_budget() {
    let events = steady(0, 100 * MIN, 1);
    let active = active_ms(0, 100 * MIN, &events, GAP, never_asked).expect("active");
    // Every gap is short: all of it counts (to its last event, 5 s past now).
    assert_eq!(active, 100 * MIN + 5_000);
    assert!(over_budget(&json!({"minutes": 90}), active, 0).is_some());
}

/// A tool that runs an hour without an event of its session (a build, a
/// gate in the worker) counts while the fleet was alive, at most its
/// gap; a host frozen meanwhile counts only the cap. A job counts the
/// same way.
#[test]
fn a_long_tool_counts_while_the_fleet_was_alive() {
    for (start, end, key) in [
        ("tool.started", "tool.completed", "toolu_1"),
        ("tool.started", "tool.failed", "toolu_1"),
        ("job.started", "job.ended", "job_1"),
    ] {
        let events = [
            event(10, MIN, start, Some(key)),
            event(90, 61 * MIN, end, Some(key)),
        ];
        let mut asked = Vec::new();
        let alive = active_ms(0, 61 * MIN, &events, GAP, |from, to| {
            asked.push((from, to));
            Ok(60 * MIN)
        });
        assert_eq!(alive, Ok(61 * MIN), "{start}");
        assert_eq!(asked, [(10, 90)]);
        let frozen = active_ms(0, 61 * MIN, &events, GAP, |_, _| Ok(MIN));
        assert_eq!(frozen, Ok(MIN + GAP), "{start}");
        // More than the gap is never credited.
        let over = active_ms(0, 61 * MIN, &events, GAP, |_, _| Ok(500 * MIN));
        assert_eq!(over, Ok(61 * MIN), "{start}");
    }
    // A tool still running counts the cap until it ends, and the fleet's
    // answer is never needed for it.
    let running = [event(1, 0, "tool.started", Some("t"))];
    assert_eq!(active_ms(0, 60 * MIN, &running, GAP, never_asked), Ok(GAP));
    // An end with another id, or one without an id, covers nothing.
    let unpaired = [
        event(1, 0, "tool.started", Some("t")),
        event(2, 60 * MIN, "tool.completed", Some("u")),
        event(3, 120 * MIN, "tool.completed", None),
    ];
    assert_eq!(
        active_ms(0, 120 * MIN, &unpaired, GAP, never_asked),
        Ok(2 * GAP)
    );
    // The fleet's error is the pass's.
    let errs = active_ms(
        0,
        61 * MIN,
        &[
            event(1, 0, "tool.started", Some("t")),
            event(2, 60 * MIN, "tool.completed", Some("t")),
        ],
        GAP,
        |_, _| Err("down".to_string()),
    );
    assert_eq!(errs, Err("down".to_string()));
}

#[test]
fn the_budget_gap_is_a_whole_number_of_seconds() {
    assert_eq!(budget_gap(None), BUDGET_GAP);
    assert_eq!(budget_gap(Some(" 90 ")), std::time::Duration::from_secs(90));
    for bad in ["", "0", "-5", "1.5", "2m", "ten"] {
        assert_eq!(budget_gap(Some(bad)), BUDGET_GAP, "{bad:?}");
    }
}

/// Objective 34: a task whose `task.held` names the active hold on its
/// source pushed nothing, so it is no landing in flight: the other
/// missions on the source do not wait for it. A `landing` task without
/// one (not held yet, or held by a hold that ended) still makes them
/// wait, as before.
#[test]
fn landing_elsewhere_ignores_a_task_waiting_behind_the_active_hold() {
    let on_source = |id: i64, hold: Option<i64>, held_by: Option<i64>| {
        let mut found = mission(0, 0, 0);
        found.id = id;
        found.source = Some("/srv/s.git".to_string());
        found.hold = hold;
        found.tasks = serde_json::from_value(json!([
            {"id": id * 10, "agent_id": "agent_a", "session_id": "session_a",
             "state": "landing", "held_by": held_by},
        ]))
        .expect("tasks");
        found
    };
    let waiting = on_source(2, None, None);
    for (hold, held_by, waits) in [
        (Some(7), Some(7), false),
        (Some(7), None, true),
        (Some(9), Some(7), true),
        (None, Some(7), true),
        (None, None, true),
    ] {
        let missions = [waiting.clone(), on_source(1, hold, held_by)];
        assert_eq!(
            super::landing_elsewhere(&missions, &missions[0]),
            waits.then_some((1, 10)),
            "hold {hold:?}, held_by {held_by:?}"
        );
    }
}

#[test]
fn the_ready_task_follows_the_acceptance_rule() {
    let mut gated = mission(0, 0, 0);
    gated.tasks = serde_json::from_value(json!([
        {"id": 1, "agent_id": "agent_a", "session_id": "session_a", "state": "reported"},
        {"id": 2, "agent_id": "agent_b", "session_id": "session_b", "state": "accepted"},
    ]))
    .expect("tasks");
    assert_eq!(gated.ready().map(|task| task.id), Some(2));
    gated.accept = "gate".to_string();
    assert_eq!(gated.ready().map(|task| task.id), Some(1));
    // A report the supervisor accepted anyway is judged too, not left
    // accepted forever.
    gated.tasks.remove(0);
    assert_eq!(gated.ready().map(|task| task.id), Some(2));
}

/// A contracted task whose report is not sealed under its latest contract
/// (`unsealed`) is never judged, reported or accepted alike: the next one
/// is.
#[test]
fn a_report_not_sealed_under_the_latest_contract_is_never_judged() {
    let mut gated = mission(0, 0, 0);
    gated.accept = "gate".to_string();
    gated.tasks = serde_json::from_value(json!([
        {"id": 1, "agent_id": "agent_a", "session_id": "session_a", "state": "reported",
         "unsealed": true},
        {"id": 2, "agent_id": "agent_b", "session_id": "session_b", "state": "accepted",
         "unsealed": true},
        {"id": 3, "agent_id": "agent_c", "session_id": "session_c", "state": "reported",
         "unsealed": false},
    ]))
    .expect("tasks");
    assert_eq!(gated.ready().map(|task| task.id), Some(3));
    gated.tasks.pop();
    assert_eq!(
        gated.ready().map(|task| task.id),
        None,
        "only unsealed ones"
    );
    assert_eq!(gated.parked().count(), 0);
}

/// A task the load-sensitive bound parked is not the ready one: the next
/// is (its mission goes on), and it is among the parked ones.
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
    .expect("tasks");
    assert_eq!(gated.ready().map(|task| task.id), Some(2));
    assert_eq!(gated.parked().map(|task| task.id).collect::<Vec<_>>(), [1]);
    gated.tasks.remove(1);
    assert_eq!(
        gated.ready().map(|task| task.id),
        None,
        "only the parked one"
    );
}

/// A task as `GATED` reads it, with a brief and a report.
fn task_of(id: i64, objective: Option<u32>, brief: &str, report: Option<&str>) -> super::Task {
    serde_json::from_value(json!({
        "id": id, "agent_id": "agent_a", "session_id": "session_a", "state": "landing",
        "objective": objective, "brief": brief, "report": report,
    }))
    .expect("a task")
}

const REPORT: &str = "## Outcome\ndone\n\n## What changed\nsummary: HARBOUR.txt now holds \
                          kestrel\n\n### Details\nOne file.\n\n## Open issues\nnone\n";

#[test]
fn an_objective_landing_names_its_title_objective_and_task_and_summarises_the_report() {
    let task = task_of(
        42,
        Some(931),
        "Objective 931: Greet the harbour with a kestrel\n\nWrite the file.\n\
             Earlier gate verdicts on this objective, newest first:\n- task 41: rejected\n",
        Some(REPORT),
    );
    let message = super::landing_message(&task, "abc123");
    let mut lines = message.lines();
    assert_eq!(
        lines.next(),
        Some("Greet the harbour with a kestrel (objective 931, task 42)")
    );
    assert_eq!(lines.next(), Some(""));
    let body: String = lines.collect::<Vec<_>>().join("\n");
    assert!(
        body.starts_with("summary: HARBOUR.txt now holds kestrel\n\n### Details\nOne file."),
        "{body}"
    );
    assert!(
        !body.contains("## Outcome") && !body.contains("Open issues"),
        "{body}"
    );
    assert!(!message.contains("task 41"), "no other task: {message}");
    assert!(
        message.ends_with("\n\nSpawn-Task: 42\nSpawn-Objective: 931\nSpawn-Head: abc123\n"),
        "{message}"
    );
    assert!(!spawn_host::names_files_outside_git(&message));
}

#[test]
fn a_landing_without_an_objective_names_its_brief_and_task() {
    let task = task_of(
        5,
        None,
        "\n\n  Fix the parser's error messages  \nMore.\n",
        Some(REPORT),
    );
    let message = super::landing_message(&task, "abc123");
    assert_eq!(
        message.lines().next(),
        Some("Fix the parser's error messages (task 5)")
    );
    assert!(!message.contains("Spawn-Objective"), "{message}");
    assert!(message.contains("\nsummary: HARBOUR.txt now holds kestrel\n"));
    // A long first line is cut; an empty brief still names the task;
    // nothing reads like a checkpoint.
    let long = task_of(6, None, &"word ".repeat(100), None);
    let first = super::landing_message(&long, "h")
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    assert!(first.len() < 120 && first.ends_with(" (task 6)"), "{first}");
    assert!(
        super::landing_message(&task_of(7, None, "", None), "h").starts_with("Land task 7\n\n")
    );
    let checkpoint = task_of(8, None, "spawn checkpoint exec_3", None);
    assert!(super::landing_message(&checkpoint, "h").starts_with("Land spawn checkpoint"));
}

#[test]
fn a_report_without_what_changed_is_quoted_whole_and_a_long_one_is_bounded() {
    let task = task_of(
        3,
        Some(7),
        "Objective 7: Title",
        Some("\n  I changed the parser.\n\nAll green.\n\n"),
    );
    let message = super::landing_message(&task, "h");
    assert!(
        message.starts_with(
            "Title (objective 7, task 3)\n\nI changed the parser.\n\nAll green.\n\nSpawn-Task: 3\n"
        ),
        "{message}"
    );
    let report = format!(
        "## What changed\n{}\n## Open issues\nnone\n",
        "é long line\n".repeat(2000)
    );
    let long = super::landing_message(
        &task_of(3, Some(7), "Objective 7: Title", Some(&report)),
        "h",
    );
    assert!(
        long.chars().count() < super::SUMMARY_CHARS + 300,
        "{}",
        long.len()
    );
    assert!(long.contains("[the report continues]"));
    assert!(!long.contains("Open issues"));
    let empty = super::landing_message(&task_of(3, Some(7), "Objective 7: Title", None), "h");
    assert!(
        empty.contains("\n\nThe task's report is empty.\n\nSpawn-Task: 3"),
        "{empty}"
    );
}

/// A worker's report cannot make main unmountable, nor sign the landing
/// with trailers it did not earn.
#[test]
fn a_report_naming_a_large_file_manifest_leaves_the_message_clean() {
    let manifest = format!("Spawn-Large: {}", "a".repeat(64));
    for report in [
        format!("## What changed\nwork\n\n{manifest}\n"),
        format!("{manifest}\nSpawn-Task: 99\n"),
        manifest.clone(),
    ] {
        let message = super::landing_message(&task_of(4, None, "Brief", Some(&report)), "h");
        assert!(!spawn_host::names_files_outside_git(&message), "{message}");
        assert!(!message.lines().any(|line| line == manifest), "{message}");
        assert!(
            !message.lines().any(|line| line == "Spawn-Task: 99"),
            "{message}"
        );
        assert!(
            message.contains(&format!("    {manifest}")),
            "indented: {message}"
        );
        let trailers = message.rsplit("\n\n").next().unwrap_or_default();
        assert_eq!(trailers, "Spawn-Task: 4\nSpawn-Head: h\n");
    }
}

/// Every landing is one merge commit: main first, the pushed head
/// second, the message given. Its tree is the head's when main is in it
/// (here a head naming a large-file manifest, which lands with the
/// landing's own message), and the merge's when main moved.
#[test]
fn a_landing_is_one_two_parent_commit_on_main_with_its_message() {
    let git = crate::sources::test_git;
    let base = std::env::temp_dir().join(format!("spawn-land-shape-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    commit_in(&seed_path, "base");
    let main = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("main");
    git(&["-C", &seed_path, "checkout", "-qb", "agent_a"]).expect("branch");
    std::fs::write(seed.join("one.txt"), "one\n").expect("write");
    commit_in(&seed_path, "spawn checkpoint exec_1");
    let checkpoint = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("checkpoint");
    std::fs::write(seed.join("two.txt"), "two\n").expect("write");
    commit_in(
        &seed_path,
        &format!("spawn checkpoint exec_2\n\nSpawn-Large: {}", "b".repeat(64)),
    );
    let head = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("head");
    git(&["-C", &seed_path, "checkout", "-q", "main"]).expect("main");
    std::fs::write(seed.join("other.txt"), "theirs\n").expect("write");
    commit_in(&seed_path, "elsewhere");
    let moved = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("moved");
    let mirror = format!("{seed_path}/.git");
    let rev = |reference: String| {
        git(&["--git-dir", &mirror, "rev-parse", &reference]).expect("rev-parse")
    };
    let task = task_of(
        9,
        Some(12),
        "Objective 12: Count the gulls",
        Some("## What changed\ngulls\n"),
    );
    let message = super::landing_message(&task, &head);

    for (main, merged) in [(main.as_str(), false), (moved.as_str(), true)] {
        let landing = super::landing_candidate(&mirror, main, &head, &message)
            .expect("a landing")
            .expect("no conflict");
        assert_eq!(rev(format!("{landing}^1")), main, "first parent: the base");
        assert_eq!(rev(format!("{landing}^2")), head, "second parent: the head");
        assert!(
            git(&[
                "--git-dir",
                &mirror,
                "rev-parse",
                "--verify",
                "-q",
                &format!("{landing}^3")
            ])
            .is_err(),
            "two parents"
        );
        let said =
            git(&["--git-dir", &mirror, "show", "-s", "--format=%B", &landing]).expect("message");
        assert_eq!(said, message.trim_end());
        assert!(
            said.starts_with("Count the gulls (objective 12, task 9)\n\ngulls\n"),
            "{said}"
        );
        assert!(
            !spawn_host::names_files_outside_git(&said),
            "the manifest stays off main"
        );
        let files = git(&["--git-dir", &mirror, "ls-tree", "--name-only", &landing]).expect("tree");
        if merged {
            assert_eq!(files, "README.md\none.txt\nother.txt\ntwo.txt", "the merge");
        } else {
            assert_eq!(
                rev(format!("{landing}^{{tree}}")),
                rev(format!("{head}^{{tree}}"))
            );
        }
        // One commit on the first-parent line; the checkpoints off it.
        let line = git(&[
            "--git-dir",
            &mirror,
            "rev-list",
            "--first-parent",
            &format!("{main}..{landing}"),
        ])
        .expect("first parents");
        assert_eq!(line, landing);
        git(&[
            "--git-dir",
            &mirror,
            "merge-base",
            "--is-ancestor",
            &checkpoint,
            &landing,
        ])
        .expect("the checkpoints stay reachable");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// Both landing commits [`super::landing_candidate`] writes (a branch
/// head with the large-file trailer, a merge with a main that moved) are
/// by [`super::LANDING_IDENTITY`], as author and as committer. Run by
/// [`landing_commits_ignore_the_hosts_git_configuration`] under a home
/// without or with a hostile git configuration; alone it checks the same
/// under the caller's.
#[test]
#[ignore = "run by landing_commits_ignore_the_hosts_git_configuration"]
fn landing_commits_are_by_the_integrator() {
    let git = crate::sources::test_git;
    let base = std::env::temp_dir().join(format!(
        "spawn-land-identity-{}-{}",
        std::process::id(),
        std::env::var("SPAWN_TEST_LANDING_CASE").unwrap_or_default()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    commit_in(&seed_path, "base");
    let main = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("main");
    // A branch head on main that names a large-file manifest.
    git(&["-C", &seed_path, "checkout", "-qb", "agent_large"]).expect("branch");
    std::fs::write(seed.join("work.txt"), "work\n").expect("write");
    let trailer = format!("work\n\nSpawn-Large: {}", "a".repeat(64));
    commit_in(&seed_path, &trailer);
    let large = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("large");
    // A branch beside a main that moved on.
    git(&["-C", &seed_path, "checkout", "-qb", "agent_late", &main]).expect("branch");
    std::fs::write(seed.join("late.txt"), "late\n").expect("write");
    commit_in(&seed_path, "late");
    let late = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("late");
    git(&["-C", &seed_path, "checkout", "-q", "main"]).expect("main");
    std::fs::write(seed.join("other.txt"), "theirs\n").expect("write");
    commit_in(&seed_path, "elsewhere");
    let moved = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("moved");
    let mirror = format!("{seed_path}/.git");

    for (main, branch) in [(main.as_str(), large.as_str()), (&moved, &late)] {
        let message = "Work (task 7)\n\nThe work.\n\nSpawn-Task: 7\n";
        let landing = super::landing_candidate(&mirror, main, branch, message)
            .expect("a landing")
            .expect("no conflict");
        assert_ne!(landing, branch, "a commit of the integrator's own");
        let said =
            git(&["--git-dir", &mirror, "show", "-s", "--format=%B", &landing]).expect("message");
        assert_eq!(said, message.trim_end(), "the integrator's message");
        assert!(!spawn_host::names_files_outside_git(&said));
        let who = git(&[
            "--git-dir",
            &mirror,
            "show",
            "-s",
            "--format=%an <%ae>%n%cn <%ce>",
            &landing,
        ])
        .expect("show");
        let expected = format!(
            "{0} <{1}>",
            super::LANDING_IDENTITY.0,
            super::LANDING_IDENTITY.1
        );
        assert_eq!(who, format!("{expected}\n{expected}"));
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// Under the git configuration of this process: a plain `git commit`
/// with the controller's git (the control: it must not get through
/// when signing is forced), then Spawn's own commits, a checkpoint (the
/// store's `commit-tree`) and a landing (the integrator's), neither of
/// them signed. The seed is made with the test's own git, which that
/// configuration does not reach. Run by
/// [`spawns_own_commits_ignore_forced_signing`].
#[test]
#[ignore = "run by spawns_own_commits_ignore_forced_signing"]
fn own_commits_under_forced_signing() {
    use spawn_core::port::{Commit, WorkspaceStore};
    let git = crate::sources::test_git;
    let base = std::env::temp_dir().join(format!("spawn-forced-signing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed directory");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("README.md"), "base\n").expect("write");
    commit_in(&seed_path, "base");
    let main = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("main");

    std::fs::write(seed.join("control.txt"), "control\n").expect("write");
    git(&["-C", &seed_path, "add", "-A"]).expect("add");
    let control = crate::sources::controller_git()
        .args([
            "-C",
            &seed_path,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
        ])
        .args(["commit", "-qm", "control"])
        .output()
        .expect("git runs");
    assert!(
        !control.status.success(),
        "signing is not forced here: {control:?}"
    );

    let mirror = format!("{seed_path}/.git");
    let store = d6_store_for_mirror(
        &base.join("work"),
        std::path::Path::new(&mirror),
        "signed-commits",
    );
    let branch = spawn_core::id::BranchName::new("agent_signed").expect("valid branch");
    store.ensure_branch(&branch, None).expect("branch");
    let workspace = store.mount(&branch).expect("mount");
    std::fs::write(
        std::path::Path::new(workspace.path()).join("work.txt"),
        "work\n",
    )
    .expect("write");
    let Commit::Created(checkpoint) = store.commit(&workspace, "work").expect("a checkpoint")
    else {
        panic!("a change");
    };
    store.unmount(&workspace).expect("unmount");
    sync_d6_branch_to_mirror(&store, std::path::Path::new(&mirror), branch.as_str());
    let message = "Work (task 7)\n\nThe work.\n\nSpawn-Task: 7\n";
    let landing = super::landing_candidate(&mirror, &main, checkpoint.as_str(), message)
        .expect("a landing")
        .expect("no conflict");
    for commit in [checkpoint.as_str(), landing.as_str()] {
        let raw = git(&["--git-dir", &mirror, "cat-file", "commit", commit]).expect("commit");
        assert!(!raw.contains("gpgsig"), "{commit} is signed: {raw}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// Spawn's own commits never sign, whatever the host's git
/// configuration says: with signing forced through the environment
/// (`GIT_CONFIG_COUNT`: `commit.gpgsign` and `tag.gpgsign` on,
/// `gpg.format=ssh`, a `user.signingkey` that does not exist), a
/// checkpoint commit and a landing commit are both made, unsigned,
/// within a bounded wait, where the controller's `git commit` fails. A
/// host whose `~/.gitconfig` signs with a key no agent holds made every
/// porcelain commit wait forever on `ssh-keygen -Y sign`.
#[test]
fn spawns_own_commits_ignore_forced_signing() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let program = std::env::current_exe().expect("the test binary");
    let missing = std::env::temp_dir().join(format!(
        "spawn-forced-signing-{}-no-such-key.pub",
        std::process::id()
    ));
    let mut child = std::process::Command::new(&program)
        .args([
            "--exact",
            "integrate::tests::own_commits_under_forced_signing",
            "--ignored",
            "--nocapture",
        ])
        .env("GIT_CONFIG_COUNT", "4")
        .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
        .env("GIT_CONFIG_VALUE_0", "true")
        .env("GIT_CONFIG_KEY_1", "tag.gpgsign")
        .env("GIT_CONFIG_VALUE_1", "true")
        .env("GIT_CONFIG_KEY_2", "gpg.format")
        .env("GIT_CONFIG_VALUE_2", "ssh")
        .env("GIT_CONFIG_KEY_3", "user.signingkey")
        .env("GIT_CONFIG_VALUE_3", &missing)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the test binary");
    let limit = Duration::from_mins(2);
    let started = Instant::now();
    while child
        .try_wait()
        .expect("wait for the test binary")
        .is_none()
    {
        if started.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("a commit under forced signing hung for {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().expect("its output");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn landing_commits_ignore_the_hosts_git_configuration() {
    let base = std::env::temp_dir().join(format!("spawn-land-homes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let empty = base.join("empty");
    std::fs::create_dir_all(&empty).expect("an empty home");
    // Another identity, no identity guessed, and every commit signed by
    // a gpg that does not exist.
    let hostile = base.join("hostile");
    std::fs::create_dir_all(&hostile).expect("a hostile home");
    std::fs::write(
        hostile.join(".gitconfig"),
        "[user]\n\tname = Someone Else\n\temail = else@example.com\n\tuseConfigOnly = true\n\
             [commit]\n\tgpgSign = true\n[gpg]\n\tprogram = /nonexistent/gpg\n",
    )
    .expect("write the hostile configuration");
    let program = std::env::current_exe().expect("the test binary");
    for (case, home) in [("empty", &empty), ("hostile", &hostile)] {
        let output = std::process::Command::new(&program)
            .args([
                "--exact",
                "integrate::tests::landing_commits_are_by_the_integrator",
                "--ignored",
                "--nocapture",
            ])
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("SPAWN_TEST_LANDING_CASE", case)
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .env_remove("EMAIL")
            .output()
            .expect("run the test binary");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{case} home: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// The controller's commit is read from its directory's name on the
/// scenarios' physical path (through the `controllers/<name>` symlink);
/// main is behind-checked against it: a descendant is ahead, the commit
/// itself, an ancestor or an unrelated commit is not, and scenarios in
/// no controller say nothing. With no commit map, a commit the repository
/// lacks is an unknown commit (objective 178), never behind.
#[test]
fn a_main_ahead_of_its_controller_is_a_descendant_of_its_commit() {
    use super::ControllerLag;
    let git = crate::sources::test_git;
    let base = std::env::temp_dir().join(format!("spawn-controller-commit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let repo_path = repo.to_string_lossy().to_string();
    std::fs::create_dir_all(&repo).expect("repo");
    git(&["init", "-q", "--initial-branch=main", &repo_path]).expect("init");
    std::fs::write(repo.join("a"), "1\n").expect("write");
    commit_in(&repo_path, "one");
    let c1 = git(&["-C", &repo_path, "rev-parse", "HEAD"]).expect("c1");
    std::fs::write(repo.join("a"), "2\n").expect("write");
    commit_in(&repo_path, "two");
    let c2 = git(&["-C", &repo_path, "rev-parse", "HEAD"]).expect("c2");
    // No commit map: each id as the repository holds it.
    let unmapped = |commit: &str| {
        Ok::<_, String>(crate::commit_now::CommitNow::of(commit, None, || {
            crate::commit_now::held(&repo, commit)
        }))
    };
    let controllers = base.join("controllers");
    std::fs::create_dir_all(controllers.join(format!("spawn-{c1}/rsi/scenarios")))
        .expect("controller");
    std::os::unix::fs::symlink(format!("spawn-{c1}"), controllers.join("spawn")).expect("link");
    let scenarios = controllers.join("spawn/rsi/scenarios");
    assert_eq!(super::controller_commit(&scenarios), Some(c1.clone()));
    assert_eq!(
        super::controller_behind(&repo, &scenarios, &c2, unmapped),
        Ok(ControllerLag::Behind(c1.clone()))
    );
    assert_eq!(
        super::controller_behind(&repo, &scenarios, &c1, unmapped),
        Ok(ControllerLag::No),
        "one commit"
    );
    // The controller ahead of main (an ancestor main): not behind.
    std::fs::create_dir_all(controllers.join(format!("spawn-{c2}/rsi/scenarios")))
        .expect("controller two");
    let ahead = controllers.join(format!("spawn-{c2}/rsi/scenarios"));
    assert_eq!(
        super::controller_behind(&repo, &ahead, &c1, unmapped),
        Ok(ControllerLag::No)
    );
    // A commit this repository does not have (and no map names): an
    // unknown commit, never behind.
    let missing = "e".repeat(40);
    let other = controllers.join(format!("spawn-{missing}/rsi/scenarios"));
    std::fs::create_dir_all(&other).expect("other");
    assert_eq!(
        super::controller_behind(&repo, &other, &c2, unmapped),
        Ok(ControllerLag::Unknown(format!(
            "the controller's commit {missing} is an unknown commit (in neither the commit map \
             nor the source)"
        )))
    );
    // Not a controller: no commit on the path, or not 40 hex digits.
    let plain = base.join("scenarios");
    std::fs::create_dir_all(&plain).expect("plain");
    assert_eq!(super::controller_commit(&plain), None);
    let short = controllers.join("spawn-abc1234/rsi/scenarios");
    std::fs::create_dir_all(&short).expect("short");
    assert_eq!(super::controller_commit(&short), None);
    assert_eq!(
        super::controller_behind(&repo, &plain, &c2, unmapped),
        Ok(ControllerLag::No)
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Objective 178: a controller built before a history rewrite
/// (`controllers/spawn-<old>`) is compared by the commit map's new id for
/// its commit: behind a descendant of the new id, not behind the new id
/// itself; a dropped commit is unknown with its sentence, and an error of
/// the map's reading is an error, not a verdict.
#[test]
fn a_controller_built_before_the_rewrite_is_compared_by_its_new_commit() {
    use super::ControllerLag;
    use crate::commit_now::CommitNow;
    let git = crate::sources::test_git;
    let base =
        std::env::temp_dir().join(format!("spawn-controller-rewrite-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let repo_path = repo.to_string_lossy().to_string();
    std::fs::create_dir_all(&repo).expect("repo");
    git(&["init", "-q", "--initial-branch=main", &repo_path]).expect("init");
    std::fs::write(repo.join("a"), "1\n").expect("write");
    commit_in(&repo_path, "new one");
    let new1 = git(&["-C", &repo_path, "rev-parse", "HEAD"]).expect("new1");
    std::fs::write(repo.join("a"), "2\n").expect("write");
    commit_in(&repo_path, "new two");
    let new2 = git(&["-C", &repo_path, "rev-parse", "HEAD"]).expect("new2");
    // The old id is no commit of this repository: the map alone knows it.
    let old = "a".repeat(40);
    let controllers = base.join("controllers");
    let scenarios = controllers.join(format!("spawn-{old}/rsi/scenarios"));
    std::fs::create_dir_all(&scenarios).expect("controller");
    let mapped = |commit: &str| {
        Ok::<_, String>(CommitNow::of(
            commit,
            (commit == old).then_some(&Some(new1.clone())),
            || false,
        ))
    };
    assert_eq!(
        super::controller_behind(&repo, &scenarios, &new2, mapped),
        Ok(ControllerLag::Behind(new1.clone()))
    );
    assert_eq!(
        super::controller_behind(&repo, &scenarios, &new1, mapped),
        Ok(ControllerLag::No)
    );
    let dropped = |commit: &str| Ok::<_, String>(CommitNow::of(commit, Some(&None), || true));
    assert_eq!(
        super::controller_behind(&repo, &scenarios, &new2, dropped),
        Ok(ControllerLag::Unknown(format!(
            "the controller's commit {old} was dropped by the history rewrite (the commit map \
             names no new commit for it)"
        )))
    );
    assert_eq!(
        super::controller_behind(&repo, &scenarios, &new2, |_: &str| Err(
            "the store is gone".to_string()
        )),
        Err("the store is gone".to_string())
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Gate v2 step 5b: the nightly's red is read from
/// `<root>/nightly/<name>.json`, `<name>` the source's last component
/// without `.git`: its `red_since` while set (a red, or a skipped run
/// during one), with the failed names; nothing for green or flaky (null),
/// no fact, a fact that is no JSON, or a source whose name nightly.sh
/// would refuse.
#[test]
fn the_nightly_red_is_the_facts_red_since() {
    let root = std::env::temp_dir().join(format!("spawn-nightly-fact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("nightly")).expect("facts");
    let source = "/live/missions/spawn.git";
    let write = |text: &str| std::fs::write(root.join("nightly/spawn.json"), text).expect("fact");
    assert_eq!(super::nightly_red(&root, source), None, "no fact");
    write(r#"{"v":1,"state":"red","failed":["023","025"],"red_since":"abc123"}"#);
    assert_eq!(
        super::nightly_red(&root, source),
        Some(super::NightlyRed {
            since: "abc123".to_string(),
            failed: vec!["023".to_string(), "025".to_string()],
        })
    );
    assert!(
        super::nightly_red(&root, "/elsewhere/spawn").is_some(),
        "the name without .git too"
    );
    write(r#"{"v":1,"state":"skipped","failed":["023"],"red_since":"abc123"}"#);
    assert!(
        super::nightly_red(&root, source).is_some(),
        "a skipped night keeps the red"
    );
    for clear in [
        r#"{"v":1,"state":"green","failed":[],"red_since":null}"#,
        r#"{"v":1,"state":"flaky","failed":[],"red_since":null}"#,
        r#"{"v":1,"state":"red","red_since":""}"#,
        "not json",
    ] {
        write(clear);
        assert_eq!(super::nightly_red(&root, source), None, "{clear}");
    }
    assert_eq!(super::nightly_red(&root, "/live/missions/.git"), None);
    assert_eq!(super::nightly_red(&root, "/live/missions/a b.git"), None);
    let _ = std::fs::remove_dir_all(&root);
}

/// `scenario-owners` under the integrator's root: `<scenario> <owner>` a
/// line, `#` comments and blank lines skipped; a scenario it does not name,
/// or no file at all, has no owner.
#[test]
fn the_scenario_owners_name_each_scenarios_root_fix_owner() {
    let root = std::env::temp_dir().join(format!("spawn-owners-{}", std::process::id()));
    std::fs::create_dir_all(&root).expect("root");
    let named = ["099.sh".to_string(), "046.sh".to_string()];
    assert_eq!(
        super::scenario_owners(&root, &named),
        [("099.sh".to_string(), None), ("046.sh".to_string(), None)],
        "no file"
    );
    std::fs::write(
        root.join(super::SCENARIO_OWNERS),
        "# scenario  owner\n\n099.sh   rev-f  # alerts.rs\n046.sh\n",
    )
    .expect("owners");
    assert_eq!(
        super::scenario_owners(&root, &named),
        [
            ("099.sh".to_string(), Some("rev-f".to_string())),
            ("046.sh".to_string(), None)
        ]
    );
    std::fs::remove_dir_all(&root).expect("clean up");
}

/// Objective 177: a stale verdict whose report's checkpoint, or else whose
/// latest checkpoint, the mirror lacks (after a history rewrite, neither the
/// commit map nor the source holds it) names it an unknown commit, read with
/// `git cat-file -e` in a mirror as `pushed_candidate` reads it. A fresh
/// verdict, and a stale one whose checkpoints are known, are as they were.
#[test]
fn a_checkpoint_the_mirror_lacks_is_named_an_unknown_commit() {
    let git = crate::sources::test_git;
    let base =
        std::env::temp_dir().join(format!("spawn-unknown-checkpoint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let seed = base.join("seed");
    std::fs::create_dir_all(&seed).expect("seed");
    let seed_path = seed.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &seed_path]).expect("init");
    std::fs::write(seed.join("file"), "w\n").expect("write");
    commit_in(&seed_path, "w");
    let known = git(&["-C", &seed_path, "rev-parse", "HEAD"]).expect("w");
    let mirror = base.join("mirror.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &seed_path, &mirror]).expect("mirror");
    let in_mirror = |commit: &str| {
        git(&[
            "--git-dir",
            &mirror,
            "cat-file",
            "-e",
            &format!("{commit}^{{commit}}"),
        ])
        .is_ok()
    };
    let unknown = "1".repeat(40);
    let stale = || Freshness::Stale("the pushed branch (p) does not contain it".to_string());

    assert_eq!(
        super::name_unknown(stale(), Some(&unknown), Some(&known), in_mirror),
        Freshness::Stale(format!(
            "the report's checkpoint {unknown} is an unknown commit (in neither the commit map \
             nor the source)"
        ))
    );
    assert_eq!(
        super::name_unknown(stale(), Some(&known), Some(&unknown), in_mirror),
        Freshness::Stale(format!(
            "the latest checkpoint {unknown} is an unknown commit (in neither the commit map nor \
             the source)"
        )),
        "the report's is known: the latest one is named"
    );
    assert_eq!(
        super::name_unknown(stale(), None, Some(&unknown), in_mirror),
        Freshness::Stale(format!(
            "the latest checkpoint {unknown} is an unknown commit (in neither the commit map nor \
             the source)"
        ))
    );
    assert_eq!(
        super::name_unknown(stale(), Some(&known), Some(&known), in_mirror),
        stale(),
        "both known"
    );
    assert_eq!(
        super::name_unknown(
            Freshness::Fresh(known.clone()),
            Some(&unknown),
            None,
            in_mirror
        ),
        Freshness::Fresh(known.clone()),
        "only a stale verdict is named"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Objective 221: a gate script that is not there, a directory, or a file
/// this process cannot read refuses the start, saying where its name came
/// from; a readable file does not.
#[test]
fn a_gate_script_that_is_not_a_readable_file_refuses_the_start() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("spawn-gate-refusal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let cwd = std::path::Path::new("/somewhere");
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
                "integrate: the gate script {} does not exist (from SPAWN_GATE); this integrator \
                 does not start",
                missing.display()
            )
            .as_str()
        )
    );
    assert_eq!(
        super::gate_refusal(&dir, true, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} is not a readable file (from SPAWN_GATE); this \
                 integrator does not start",
                dir.display()
            )
            .as_str()
        )
    );
    let gate = dir.join("gate.sh");
    std::fs::write(&gate, "exit 0\n").expect("gate");
    assert_eq!(
        super::gate_refusal(&gate, true, cwd),
        None,
        "a readable file"
    );
    std::fs::set_permissions(&gate, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::read(&gate).is_err() {
        assert!(
            super::gate_refusal(&gate, true, cwd)
                .is_some_and(|refusal| refusal.contains("is not a readable file (from SPAWN_GATE)")),
            "a file this process cannot read"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Objective 221: the lock's holder for a person: its connection's name and
/// when it connected, in UTC; an unnamed one by its server pid.
#[test]
fn the_locks_holder_is_named_with_when_it_connected() {
    assert_eq!(
        super::holder_text(&serde_json::json!({
            "pid": 77, "name": "spawn integrate pid=4242", "connected_ms": 1_794_110_400_000_i64,
        })),
        "spawn integrate pid=4242, connected at 2026-11-08 04:00:00 UTC"
    );
    assert_eq!(
        super::holder_text(&serde_json::json!({"pid": 77, "name": "", "connected_ms": null})),
        "an unnamed connection, server pid 77"
    );
    assert_eq!(
        super::lock_name(),
        format!("spawn integrate pid={}", std::process::id())
    );
}

/// A fake /proc under a scratch directory, removed on drop: each process
/// a directory with the files given.
struct FakeProc(std::path::PathBuf);

impl FakeProc {
    fn new(case: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "spawn-fake-proc-{case}-{}-{}",
            std::process::id(),
            fastrand_name()
        ));
        std::fs::create_dir_all(&dir).expect("the fake /proc");
        Self(dir)
    }

    /// Process `pid` named `comm` (none: no comm file) whose parent is
    /// `parent` (none: no stat file).
    fn process(&self, pid: u32, comm: Option<&str>, parent: Option<u32>) {
        let dir = self.0.join(pid.to_string());
        std::fs::create_dir_all(&dir).expect("a process");
        if let Some(comm) = comm {
            std::fs::write(dir.join("comm"), format!("{comm}\n")).expect("comm");
            if let Some(parent) = parent {
                std::fs::write(
                    dir.join("stat"),
                    format!("{pid} ({comm}) S {parent} {pid} {pid} 0 -1 4194560 100 0 0 0\n"),
                )
                .expect("stat");
            }
        } else if let Some(parent) = parent {
            std::fs::write(dir.join("stat"), format!("{pid} (x) S {parent} 1 1\n")).expect("stat");
        }
    }

    fn cgroup(&self, pid: u32, text: &str) {
        std::fs::write(self.0.join(pid.to_string()).join("cgroup"), text).expect("cgroup");
    }
}

impl Drop for FakeProc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(from_env: bool, once: bool) -> super::Start<'static> {
    super::Start {
        gate: std::path::Path::new("/w/scripts/rsi/gate.sh"),
        gate_from_env: from_env,
        root: std::path::Path::new("/w/ws"),
        once,
    }
}

/// Objective 234: `integrator.started` names the process, its parent's
/// comm, its ancestors up to pid 1 (a comm holding ")" read by the last
/// ")"), the unified cgroup's path after a v1 line, and the start's own
/// fields.
#[test]
fn the_start_record_names_the_process_its_ancestors_and_cgroup() {
    let proc = FakeProc::new("names");
    proc.process(1, Some("systemd"), Some(0));
    proc.process(40, Some("sshd"), Some(1));
    proc.process(50, Some("st) 1 (234"), Some(40));
    proc.process(60, Some("spawn"), Some(50));
    proc.cgroup(
        60,
        "12:pids:/user.slice\n0::/user.slice/spawn-integrate.service\n",
    );
    let record = super::started_record(
        &proc.0,
        60,
        999,
        Some(std::path::Path::new("/w")),
        &start(true, true),
    );
    assert_eq!(
        record,
        json!({
            "type": "integrator.started", "pid": 60, "ppid": 50, "parent_comm": "st) 1 (234",
            "ancestors": [{"pid": 50, "comm": "st) 1 (234"}, {"pid": 40, "comm": "sshd"},
                          {"pid": 1, "comm": "systemd"}],
            "cwd": "/w", "cgroup": "/user.slice/spawn-integrate.service",
            "gate": "/w/scripts/rsi/gate.sh", "gate_from_env": true, "root": "/w/ws", "once": true,
        })
    );
}

/// What cannot be read is null; a missing stat or ancestor ends the list;
/// the list stops at 16.
#[test]
fn what_the_start_record_cannot_read_is_null_and_the_ancestors_end() {
    // No stat of its own: the parent pid given; no comm, no cgroup.
    let proc = FakeProc::new("unread");
    proc.process(60, Some("spawn"), None);
    let record = super::started_record(&proc.0, 60, 77, None, &start(false, false));
    assert_eq!(record["ppid"], 77);
    assert_eq!(record["parent_comm"], json!(null));
    assert_eq!(record["ancestors"], json!([]));
    assert_eq!(record["cwd"], json!(null));
    assert_eq!(record["cgroup"], json!(null));
    // A v1-only cgroup: null.
    proc.cgroup(60, "12:pids:/user.slice\n");
    assert_eq!(
        super::started_record(&proc.0, 60, 77, None, &start(false, false))["cgroup"],
        json!(null)
    );
    // An ancestor with no stat ends the list after it; one with no comm
    // ends it before it.
    proc.process(70, Some("bash"), None);
    proc.process(61, Some("spawn"), Some(70));
    assert_eq!(
        super::started_record(&proc.0, 61, 0, None, &start(false, false))["ancestors"],
        json!([{"pid": 70, "comm": "bash"}])
    );
    proc.process(80, None, Some(1));
    proc.process(62, Some("spawn"), Some(80));
    assert_eq!(
        super::started_record(&proc.0, 62, 0, None, &start(false, false))["ancestors"],
        json!([])
    );
    // A chain of 20 above it: 16 named.
    let deep = FakeProc::new("deep");
    deep.process(1, Some("init"), Some(0));
    for pid in 2..=21 {
        deep.process(pid, Some("sh"), Some(pid - 1));
    }
    deep.process(100, Some("spawn"), Some(21));
    let ancestors =
        super::started_record(&deep.0, 100, 0, None, &start(false, false))["ancestors"].clone();
    assert_eq!(ancestors.as_array().map(Vec::len), Some(16));
    assert_eq!(ancestors[0]["pid"], 21);
    assert_eq!(ancestors[15]["pid"], 6);
}

/// The start's line on stdout, in both SPAWN_GATE forms; unknown values
/// say "unknown".
#[test]
fn the_start_line_says_who_started_it_and_where_its_gate_is_from() {
    let proc = FakeProc::new("line");
    proc.process(50, Some("bash"), Some(1));
    proc.process(60, Some("spawn"), Some(50));
    proc.cgroup(60, "0::/user.slice/session-3.scope\n");
    let record = super::started_record(
        &proc.0,
        60,
        0,
        Some(std::path::Path::new("/w")),
        &start(true, false),
    );
    assert_eq!(
        super::started_line(&record),
        "integrate: started as pid 60 by bash (pid 50) in /w, cgroup /user.slice/session-3.scope; \
         gate /w/scripts/rsi/gate.sh (from SPAWN_GATE)"
    );
    let bare = FakeProc::new("bare");
    let record = super::started_record(&bare.0, 60, 7, None, &start(false, false));
    assert_eq!(
        super::started_line(&record),
        "integrate: started as pid 60 by unknown (pid 7) in unknown, cgroup unknown; gate \
         /w/scripts/rsi/gate.sh (SPAWN_GATE unset: the default, read from the working directory)"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn d6_judge_inspects_pending_merge_conflict_markers_and_patch_without_git_mirror() {
    use spawn_core::id::BranchName;
    use spawn_core::port::{Commit, WorkspaceStore};
    use spawn_host::{
        CasMerkleStore, D6RefKind, InMemoryRefLedger, LocalWorkspaceStore, PublishRequest,
        WorkspaceBackend, claim_root,
    };
    use std::sync::Arc;

    let base_dir = std::env::temp_dir().join(format!(
        "spawn-int-d6-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&base_dir);
    let root = base_dir.join("d6-root");
    claim_root(&root, WorkspaceBackend::D6).expect("claim d6");

    let cas = Arc::new(CasMerkleStore::open(root.join(".d6/cas")).expect("cas"));
    let ledger = Arc::new(InMemoryRefLedger::new());
    let opts = spawn_host::workspace::D6StoreOptions::new(
        Arc::clone(&cas),
        ledger,
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    );
    let local = LocalWorkspaceStore::d6("d6-judge-proj", &root, opts);
    let d6 = local.d6_workspace();
    let d6_ledger = d6.ledger();

    // Seed main at m1 with `.gitattributes` lowering marker threshold in `custom/` and clean file.
    let (b_attr, s_attr) = cas
        .put_bytes_blob(b"*.c conflict-marker-size=5\n")
        .expect("attr");
    let (b_clean, s_clean) = cas.put_bytes_blob(b"clean\n").expect("clean");
    let sub_tree = cas
        .put_tree_cached(
            &spawn_cas::Tree::from_entries(vec![
                spawn_cas::TreeEntry::file(b".gitattributes".to_vec(), &b_attr, s_attr),
                spawn_cas::TreeEntry::file(b"code.c".to_vec(), &b_clean, s_clean),
            ])
            .expect("sub"),
        )
        .expect("sub tree");
    let main_tree = cas
        .put_tree_cached(
            &spawn_cas::Tree::from_entries(vec![spawn_cas::TreeEntry::dir(
                b"custom".to_vec(),
                &sub_tree,
            )])
            .expect("main tree"),
        )
        .expect("main");
    let body_main =
        spawn_host::format_commit_body("t <t@t> 1000 +0000", "t <t@t> 1000 +0000", "main\n");
    let main_pub = cas
        .publish_snapshot(
            d6_ledger.as_ref().as_ref(),
            &PublishRequest {
                project: "d6-judge-proj",
                ref_name: "main",
                kind: D6RefKind::Main,
                expected_ref: None,
                tree: &main_tree,
                parents: &[],
                commit_body: &body_main,
                created_at_ms: 1_000_000,
                reason: "test:main",
                landing_task_id: None,
            },
        )
        .expect("publish main");
    let main_oid = main_pub.git_oid.to_hex();

    // Create worker commit with 5-char conflict markers (caught by custom/.gitattributes).
    let agent = "agent_d6_judge";
    let branch = BranchName::new(agent).expect("branch");
    local.ensure_branch(&branch, None).expect("ensure_branch");
    let ws = local.mount(&branch).expect("mount");
    std::fs::write(
        std::path::Path::new(ws.path()).join("custom/code.c"),
        "<<<<<\nleft\n=====\nright\n>>>>>\n",
    )
    .expect("write marked");
    let Commit::Created(marked_commit) = local.commit(&ws, "marked").expect("commit marked") else {
        panic!("expected Created");
    };
    let marked_oid = marked_commit.as_str().to_string();

    // Write a D6-format `.merge/<agent>` file (with sha256: digests); verify native detection.
    let merge_file = spawn_host::canonical_root(&root).join(".merge").join(agent);
    std::fs::create_dir_all(merge_file.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &merge_file,
        format!(
            "pending-merge\0{}\0{}\0custom/code.c\0",
            main_pub.snapshot, main_pub.snapshot
        ),
    )
    .expect("write pending");
    assert!(super::Judge::store_has_pending_merge(&local, agent));

    let nonexistent_mirror = base_dir.join("nonexistent-mirror.git");
    assert_eq!(
        super::Judge::store_tree_id(&local, &nonexistent_mirror.to_string_lossy(), &main_oid)
            .expect("tree id"),
        main_tree.to_string()
    );
    let markers = super::Judge::store_conflict_markers(
        &local,
        &nonexistent_mirror.to_string_lossy(),
        &main_oid,
        &marked_oid,
    )
    .expect("conflict markers");
    assert_eq!(markers, vec!["custom/code.c".to_string()]);

    // Resolve markers in small clean commit and test D6 patch length + landing candidate.
    std::fs::write(
        std::path::Path::new(ws.path()).join("custom/code.c"),
        "resolved\n",
    )
    .expect("write clean");
    let Commit::Created(clean_commit) = local.commit(&ws, "resolved").expect("commit clean") else {
        panic!("expected Created");
    };
    let clean_oid = clean_commit.as_str().to_string();
    assert!(
        super::Judge::store_conflict_markers(
            &local,
            &nonexistent_mirror.to_string_lossy(),
            &main_oid,
            &clean_oid
        )
        .expect("no markers")
        .is_empty()
    );
    let small_len = super::Judge::store_patch_len(
        &local,
        &nonexistent_mirror.to_string_lossy(),
        &main_oid,
        &clean_oid,
        super::MAX_PATCH_BYTES,
    )
    .expect("small patch");
    assert!(
        small_len > 0 && small_len < super::MAX_PATCH_BYTES,
        "{small_len}"
    );

    let land_msg = "Clean work (task 9)\n\nResolved.\n\nSpawn-Task: 9\nSpawn-Head: deadbeef\n";
    let cand_oid = super::Judge::d6_landing_candidate(d6, &main_oid, &clean_oid, land_msg)
        .expect("d6 landing candidate")
        .expect("clean merge");
    let cand_snap = d6_ledger
        .get_snapshot_by_oid(&spawn_cas::GitOid::parse_hex(&cand_oid).expect("hex"))
        .expect("lookup")
        .expect("recorded in RefLedger");
    assert_eq!(cand_snap.parents.len(), 2);
    // Project main must NOT have moved.
    assert_eq!(
        d6.main_snapshot().expect("main").expect("some").id,
        main_pub.snapshot
    );

    // Oversized change exceeds the bound cleanly without touching git.
    let limit = 2048;
    let big = "x".repeat(limit + 2048);
    std::fs::write(std::path::Path::new(ws.path()).join("big.txt"), big).expect("write big");
    let Commit::Created(big_commit) = local.commit(&ws, "oversized").expect("commit big") else {
        panic!("expected Created");
    };
    let big_len = super::Judge::store_patch_len(
        &local,
        &nonexistent_mirror.to_string_lossy(),
        &main_oid,
        big_commit.as_str(),
        limit,
    )
    .expect("big patch");
    assert!(big_len > limit, "{big_len}");
    assert!(!nonexistent_mirror.exists());

    local.unmount(&ws).expect("unmount");
    let _ = std::fs::remove_dir_all(&base_dir);
}

#[test]
fn integrate_d6_ledger_outage_fails_closed_instead_of_falling_back_to_git() {
    use spawn_host::{
        CasMerkleStore, D6StoreError, DynRefLedger, LedgerRef, LedgerSnapshot, LocalWorkspaceStore,
        RefLedger, workspace::D6StoreOptions,
    };

    struct FaultyRefLedger;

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
            Err(D6StoreError::Ledger("injected ledger outage".to_string()))
        }

        fn get_snapshot(
            &self,
            _: &spawn_cas::Digest,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            Err(D6StoreError::Ledger("injected ledger outage".to_string()))
        }

        fn get_snapshot_by_oid(
            &self,
            _: &spawn_cas::GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            Err(D6StoreError::Ledger("injected ledger outage".to_string()))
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
            Err(D6StoreError::Ledger("injected ledger outage".to_string()))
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
            Err(D6StoreError::Ledger("injected ledger outage".to_string()))
        }

        fn list_refs(&self, _: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            Err(D6StoreError::Ledger("injected ledger outage".to_string()))
        }
    }

    let tmp = std::env::temp_dir().join(format!(
        "spawn-int-d6-outage-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let mirror_s = tmp.join("mirror.git").to_string_lossy().into_owned();
    let main_oid = "11".repeat(20);
    let faulty_root = tmp.join("faulty-root");
    let faulty_cas = std::sync::Arc::new(
        CasMerkleStore::open(faulty_root.join(".d6/cas")).expect("open faulty cas"),
    );
    let faulty_ledger: DynRefLedger = std::sync::Arc::new(FaultyRefLedger);
    let faulty_repo = LocalWorkspaceStore::d6(
        &mirror_s,
        &faulty_root,
        D6StoreOptions::new(
            faulty_cas,
            faulty_ledger,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ),
    );
    let err = super::Judge::lookup_d6_snapshot(faulty_repo.d6_workspace(), &main_oid)
        .err()
        .expect("lookup must fail closed");
    assert!(err.contains("injected ledger outage"), "{err}");

    for res in [
        super::Judge::store_tree_id(&faulty_repo, &mirror_s, &main_oid).map(|_| ()),
        super::Judge::store_conflict_markers(&faulty_repo, &mirror_s, &main_oid, &main_oid)
            .map(|_| ()),
        super::Judge::store_patch_len(
            &faulty_repo,
            &mirror_s,
            &main_oid,
            &main_oid,
            super::MAX_PATCH_BYTES,
        )
        .map(|_| ()),
    ] {
        let e = res.expect_err("must propagate ledger outage instead of using mirror git");
        assert!(e.contains("injected ledger outage"), "{e}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn integrate_d6_corrupt_cas_tree_fails_closed_and_absent_oid_returns_not_in_d6() {
    use spawn_host::{
        CasMerkleStore, DynRefLedger, LocalWorkspaceStore, RefLedger, workspace::D6StoreOptions,
    };

    let tmp = std::env::temp_dir().join(format!(
        "spawn-int-d6-corrupt-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let mirror_s = tmp.join("mirror.git").to_string_lossy().into_owned();
    let corrupt_root = tmp.join("corrupt-root");
    let corrupt_cas = std::sync::Arc::new(
        CasMerkleStore::open(corrupt_root.join(".d6/cas")).expect("open corrupt cas"),
    );
    let mem_concrete = std::sync::Arc::new(TestBorderLedger::default());
    let (seed_blob, seed_size) = corrupt_cas.put_bytes_blob(b"seed\n").expect("seed blob");
    let seed_tree = corrupt_cas
        .put_tree_cached(
            &spawn_cas::Tree::from_entries(vec![spawn_cas::TreeEntry::file(
                b"seed.txt".to_vec(),
                &seed_blob,
                seed_size,
            )])
            .expect("seed tree"),
        )
        .expect("put seed tree");
    let seed_body =
        spawn_host::format_commit_body("t <t@t> 1000 +0000", "t <t@t> 1000 +0000", "seed\n");
    let main_pub = corrupt_cas
        .publish_snapshot(
            mem_concrete.as_ref(),
            &spawn_host::PublishRequest {
                project: &mirror_s,
                ref_name: "main",
                kind: spawn_host::D6RefKind::Main,
                expected_ref: None,
                tree: &seed_tree,
                parents: &[],
                commit_body: &seed_body,
                created_at_ms: 1_700_000_000_000,
                reason: "test:seed",
                landing_task_id: None,
            },
        )
        .expect("publish seed main");
    let seeded_main_oid = main_pub.git_oid.to_hex();
    let bogus_tree =
        spawn_cas::Digest::parse(&format!("sha256:{}", "ff".repeat(32))).expect("bogus digest");
    let bad_git_oid = spawn_cas::GitOid::parse_hex(&"de".repeat(20)).expect("bad oid");
    let bad_snap_id =
        spawn_cas::Digest::parse(&format!("sha256:{}", "ee".repeat(32))).expect("bad snap digest");
    mem_concrete
        .record_snapshot(
            &bad_snap_id,
            &bad_git_oid,
            &bogus_tree,
            std::slice::from_ref(&main_pub.snapshot),
            &mirror_s,
            1_700_000_001_000,
        )
        .expect("record missing-tree snap");
    let corrupt_repo = LocalWorkspaceStore::d6(
        &mirror_s,
        &corrupt_root,
        D6StoreOptions::new(
            corrupt_cas,
            mem_concrete as DynRefLedger,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ),
    );
    let bad_hex = bad_git_oid.to_hex();
    let cm_err =
        super::Judge::store_conflict_markers(&corrupt_repo, &mirror_s, &seeded_main_oid, &bad_hex)
            .expect_err("corrupt/missing D6 tree must fail closed in conflict_markers");
    assert!(!cm_err.is_empty());
    let pl_err = super::Judge::store_patch_len(
        &corrupt_repo,
        &mirror_s,
        &seeded_main_oid,
        &bad_hex,
        super::MAX_PATCH_BYTES,
    )
    .expect_err("corrupt/missing D6 tree must fail closed in patch_len");
    assert!(!pl_err.is_empty());

    // Absent OID cleanly returns NotInD6 and allows non-D6 fallback.
    let absent_oid = "ab".repeat(20);
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(corrupt_repo.d6_workspace(), &absent_oid)
            .expect("absent oid lookup succeeds as NotInD6"),
        super::D6SnapshotLookup::NotInD6
    ));
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A [`spawn_host::RefLedger`] wrapper that counts `get_snapshot` calls so a
/// test can prove `Judge::d6_is_ancestor` resolves nodes from the local CAS
/// first and only touches the ledger for snapshots the CAS lacks.
struct CountingLedger {
    inner: std::sync::Arc<TestBorderLedger>,
    gets: std::sync::atomic::AtomicUsize,
    fail_oid_lookup: std::sync::atomic::AtomicBool,
    fail_list_refs: std::sync::atomic::AtomicBool,
    fail_next_ref_publish: std::sync::atomic::AtomicBool,
}

impl CountingLedger {
    fn new() -> std::sync::Arc<Self> {
        Self::wrapping(std::sync::Arc::new(TestBorderLedger::default()))
    }

    fn wrapping(inner: std::sync::Arc<TestBorderLedger>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            inner,
            gets: std::sync::atomic::AtomicUsize::new(0),
            fail_oid_lookup: std::sync::atomic::AtomicBool::new(false),
            fail_list_refs: std::sync::atomic::AtomicBool::new(false),
            fail_next_ref_publish: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn get_snapshot_calls(&self) -> usize {
        self.gets.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn fail_oid_lookup(&self, fail: bool) {
        self.fail_oid_lookup
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    fn fail_list_refs(&self, fail: bool) {
        self.fail_list_refs
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    fn fail_next_ref_publish(&self) {
        self.fail_next_ref_publish
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn take_ref_publish_failure(&self) -> bool {
        self.fail_next_ref_publish
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }
}

impl spawn_host::RefLedger for CountingLedger {
    fn record_snapshot(
        &self,
        id: &spawn_cas::Digest,
        git_oid: &spawn_cas::GitOid,
        tree: &spawn_cas::Digest,
        parents: &[spawn_cas::Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<spawn_cas::Digest, spawn_host::D6StoreError> {
        self.inner
            .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
    }

    fn get_snapshot(
        &self,
        id: &spawn_cas::Digest,
    ) -> Result<Option<spawn_host::LedgerSnapshot>, spawn_host::D6StoreError> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &spawn_cas::GitOid,
    ) -> Result<Option<spawn_host::LedgerSnapshot>, spawn_host::D6StoreError> {
        if self
            .fail_oid_lookup
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(spawn_host::D6StoreError::Ledger(
                "injected get_snapshot_by_oid outage".to_string(),
            ));
        }
        self.inner.get_snapshot_by_oid(git_oid)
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
        if self.take_ref_publish_failure() {
            return Err(spawn_host::D6StoreError::OidMismatch {
                what: "ref",
                expected: new_snapshot.to_string(),
                actual: "injected concurrent ref movement".to_string(),
            });
        }
        self.inner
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
        if self.take_ref_publish_failure() {
            return Err(spawn_host::D6StoreError::OidMismatch {
                what: "ref",
                expected: new_snapshot.to_string(),
                actual: "injected concurrent main movement".to_string(),
            });
        }
        self.inner
            .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
    }

    fn list_refs(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<spawn_host::LedgerRef>, spawn_host::D6StoreError> {
        if self
            .fail_list_refs
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(spawn_host::D6StoreError::Ledger(
                "injected list_refs outage".to_string(),
            ));
        }
        self.inner.list_refs(project)
    }

    fn list_projects(&self) -> Result<Vec<String>, spawn_host::D6StoreError> {
        self.inner.list_projects()
    }
}

/// Unique scratch directory for the CAS-first ancestry test.
fn ancestor_cas_tmp_dir() -> std::path::PathBuf {
    let tmp = std::env::temp_dir().join(format!(
        "spawn-d6-ancestor-cas-{}-{}-{:?}",
        std::process::id(),
        fastrand_name(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create test tmp");
    tmp
}

/// Put one snapshot envelope into a local `CasMerkleStore`.
fn put_ancestor_snapshot(
    cas: &spawn_host::CasMerkleStore,
    tree: &spawn_cas::Digest,
    parents: Vec<spawn_cas::Digest>,
    body: &[u8],
) -> spawn_cas::Digest {
    let snapshot = spawn_cas::Snapshot {
        tree: tree.clone(),
        parents,
        commit_body: body.to_vec(),
    };
    cas.cas()
        .put_merkle_snapshot(&snapshot)
        .expect("put merkle snapshot")
}

/// Build a `D6Workspace` backed by a counting ledger for one case directory.
fn ancestor_d6(
    tmp: &std::path::Path,
    case: &str,
    cas: std::sync::Arc<spawn_host::CasMerkleStore>,
    ledger: std::sync::Arc<CountingLedger>,
) -> spawn_host::D6Workspace<CountingLedger> {
    spawn_host::D6Workspace::new(
        "ancestor-cas",
        tmp.join(format!("root-{case}")),
        cas,
        ledger,
        spawn_host::DEFAULT_MAX_FILE_BYTES,
    )
}

/// Case A: a three-commit chain (`root <- mid <- desc`) wholly in the local
/// CAS resolves ancestry with zero ledger reads; a disjoint chain costs zero
/// ledger reads on the negative walk too.
fn ancestor_case_local_cas_chain(tmp: &std::path::Path, empty_tree: &spawn_cas::Digest) {
    let cas_a = std::sync::Arc::new(
        spawn_host::CasMerkleStore::open(tmp.join("cas-a")).expect("open cas a"),
    );
    cas_a.cas().put_empty_tree().expect("empty tree a");
    let root = put_ancestor_snapshot(cas_a.as_ref(), empty_tree, vec![], b"root commit body\n");
    let mid = put_ancestor_snapshot(
        cas_a.as_ref(),
        empty_tree,
        vec![root.clone()],
        b"middle body\n",
    );
    let desc = put_ancestor_snapshot(
        cas_a.as_ref(),
        empty_tree,
        vec![mid.clone()],
        b"desc body\n",
    );
    let ledger_a = CountingLedger::new();
    let d6_a = ancestor_d6(tmp, "a", cas_a.clone(), ledger_a.clone());
    assert!(
        super::Judge::d6_is_ancestor(&d6_a, &root, &desc).expect("ancestor walk ok"),
        "root must be an ancestor of desc using only local CAS snapshots"
    );
    assert_eq!(
        ledger_a.get_snapshot_calls(),
        0,
        "every BFS node must come from the local CAS, not the RefLedger"
    );

    let other_root = put_ancestor_snapshot(cas_a.as_ref(), empty_tree, vec![], b"other root\n");
    let other_desc = put_ancestor_snapshot(
        cas_a.as_ref(),
        empty_tree,
        vec![other_root.clone()],
        b"other desc\n",
    );
    assert!(
        !super::Judge::d6_is_ancestor(&d6_a, &root, &other_desc).expect("disjoint walk ok"),
        "a disjoint chain must not be reported as an ancestor"
    );
    assert_eq!(
        ledger_a.get_snapshot_calls(),
        0,
        "the negative walk must also stay on the local CAS"
    );
}

/// Case B: the middle envelope is absent from the CAS but recorded in the
/// ledger; the walk reads it from the ledger exactly once and reaches `anc`.
fn ancestor_case_ledger_fallback(tmp: &std::path::Path, empty_tree: &spawn_cas::Digest) {
    use spawn_host::RefLedger as _;

    let cas_b = std::sync::Arc::new(
        spawn_host::CasMerkleStore::open(tmp.join("cas-b")).expect("open cas b"),
    );
    cas_b.cas().put_empty_tree().expect("empty tree b");
    let anc = put_ancestor_snapshot(cas_b.as_ref(), empty_tree, vec![], b"ancestor root\n");
    let ledger_only = spawn_cas::Snapshot {
        tree: empty_tree.clone(),
        parents: vec![anc.clone()],
        commit_body: b"ledger-only middle\n".to_vec(),
    };
    // Canonical id exactly as `put_merkle_snapshot` computes it, without
    // writing the envelope into cas_b.
    let middle_id =
        spawn_cas::sha256_of(&ledger_only.encode().expect("encode ledger-only snapshot"));
    let desc_b = put_ancestor_snapshot(
        cas_b.as_ref(),
        empty_tree,
        vec![middle_id.clone()],
        b"desc over the ledger-only middle\n",
    );
    let ledger_b = CountingLedger::new();
    let zero_oid = spawn_cas::GitOid::parse_hex(&"0".repeat(40)).expect("zero git oid");
    ledger_b
        .inner
        .record_snapshot(
            &middle_id,
            &zero_oid,
            empty_tree,
            std::slice::from_ref(&anc),
            "ancestor-cas",
            1_700_000_000_000,
        )
        .expect("seed the ledger-only middle row");
    let d6_b = ancestor_d6(tmp, "b", cas_b.clone(), ledger_b.clone());
    assert!(
        super::Judge::d6_is_ancestor(&d6_b, &anc, &desc_b).expect("fallback ancestor walk ok"),
        "ancestor must be reached through the CAS-missing, ledger-present middle"
    );
    assert_eq!(
        ledger_b.get_snapshot_calls(),
        1,
        "only the CAS-missing middle may fall back to one RefLedger read"
    );
}

/// Case C: a corrupt snapshot object is a real CAS error, not a missing one:
/// it propagates and must not trigger the ledger fallback.
fn ancestor_case_corruption_propagates(tmp: &std::path::Path, empty_tree: &spawn_cas::Digest) {
    let cas_c = std::sync::Arc::new(
        spawn_host::CasMerkleStore::open(tmp.join("cas-c")).expect("open cas c"),
    );
    let anc_c = put_ancestor_snapshot(cas_c.as_ref(), empty_tree, vec![], b"case c ancestor\n");
    let corrupt_id = put_ancestor_snapshot(
        cas_c.as_ref(),
        empty_tree,
        vec![anc_c.clone()],
        b"corrupt me\n",
    );
    let object_path = cas_c.cas().object_path(&corrupt_id);
    std::fs::remove_file(&object_path).expect("remove the real snapshot object");
    std::fs::write(&object_path, b"corrupt-bytes").expect("plant a corrupt object");
    let ledger_c = CountingLedger::new();
    let d6_c = ancestor_d6(tmp, "c", cas_c.clone(), ledger_c.clone());
    let error = super::Judge::d6_is_ancestor(&d6_c, &anc_c, &corrupt_id)
        .expect_err("a corrupt CAS snapshot must propagate rather than fall back");
    assert!(
        error.contains("hashes to") || error.contains("CAS error") || error.contains("malformed"),
        "expected a CAS corruption error, got: {error}"
    );
    assert_eq!(
        ledger_c.get_snapshot_calls(),
        0,
        "corruption must not be swallowed into the RefLedger fallback"
    );
}

/// Case D: a chain mixing a legacy `spawn-snapshot-v1` root (as
/// `publish_snapshot`/border imports write) with native `spawn-commit-v2`
/// commits (as the D6 commit path writes) resolves entirely from the local
/// CAS with zero ledger reads; the walk must decode both object formats.
fn ancestor_case_commit_v2_chain(tmp: &std::path::Path, empty_tree: &spawn_cas::Digest) {
    use spawn_cas::{CommitActor, CommitIntent, CommitOrigin, CommitV2, WorkBoundary, WorkChange};

    let cas_d = std::sync::Arc::new(
        spawn_host::CasMerkleStore::open(tmp.join("cas-d")).expect("open cas d"),
    );
    cas_d.cas().put_empty_tree().expect("empty tree d");
    let v1_root = put_ancestor_snapshot(cas_d.as_ref(), empty_tree, vec![], b"v1 main root\n");
    let v2_mid = cas_d
        .cas()
        .put_commit_v2(&CommitV2 {
            tree: empty_tree.clone(),
            parents: vec![v1_root.clone()],
            at_ms: 1_700_000_000_100,
            actor: CommitActor::Agent {
                id: "agent-d".to_string(),
                execution_id: None,
                model_label: None,
                preset_id: None,
            },
            intent: CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Edit,
                    boundary: WorkBoundary::Checkpoint,
                },
                task_id: Some(252),
                transcript_ref: None,
                message: "v2 middle".to_string(),
            },
            git_compat_body: None,
        })
        .expect("put v2 middle commit");
    let v2_desc = cas_d
        .cas()
        .put_commit_v2(&CommitV2 {
            tree: empty_tree.clone(),
            parents: vec![v2_mid.clone()],
            at_ms: 1_700_000_000_200,
            actor: CommitActor::Agent {
                id: "agent-d".to_string(),
                execution_id: None,
                model_label: None,
                preset_id: None,
            },
            intent: CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Edit,
                    boundary: WorkBoundary::Checkpoint,
                },
                task_id: Some(252),
                transcript_ref: None,
                message: "v2 desc".to_string(),
            },
            git_compat_body: None,
        })
        .expect("put v2 desc commit");
    let ledger_d = CountingLedger::new();
    let d6_d = ancestor_d6(tmp, "d", cas_d.clone(), ledger_d.clone());
    assert!(
        super::Judge::d6_is_ancestor(&d6_d, &v1_root, &v2_desc)
            .expect("mixed-format ancestor walk ok"),
        "a v1 snapshot root must be an ancestor of a v2 commit descendant via local CAS"
    );
    assert_eq!(
        ledger_d.get_snapshot_calls(),
        0,
        "both commit formats must resolve from the local CAS without ledger reads"
    );
}

/// `d6_is_ancestor` walks a multi-commit chain from the local `CasMerkleStore`
/// with zero `RefLedger::get_snapshot` calls when every commit object is on
/// disk (both `spawn-snapshot-v1` and native `spawn-commit-v2`); a node
/// missing from the CAS falls back to the ledger exactly once; and a real CAS
/// corruption propagates instead of triggering the fallback.
#[test]
fn d6_is_ancestor_reads_local_cas_first_and_falls_back_to_ledger() {
    let tmp = ancestor_cas_tmp_dir();
    let empty_tree = spawn_cas::empty_tree_digest();
    ancestor_case_local_cas_chain(&tmp, &empty_tree);
    ancestor_case_ledger_fallback(&tmp, &empty_tree);
    ancestor_case_corruption_propagates(&tmp, &empty_tree);
    ancestor_case_commit_v2_chain(&tmp, &empty_tree);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// When `main` advances externally on the mission source and is fetched into
/// the bare mirror while a worker branch is already in D6 (and the new main is
/// not), the `judge_pushed` main-sync helper imports the mirror into D6 with
/// the border adapter and the previously failing
/// `Judge::store_conflict_markers` call then succeeds instead of reporting
/// `commit <main> missing from D6 RefLedger`.
#[test]
fn judge_main_sync_imports_external_main_before_conflict_markers() {
    let tag = format!("d6-judge-main-sync-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let agent = "alice";

    // The agent's branch is forked from the seeded main, gets a non-overlapping
    // file, is committed in D6 and exported/pushed into the mirror/source.
    agent_with_work(&store, &mirror, &source, agent, |directory| {
        std::fs::write(directory.join("worker-only.txt"), b"worker work\n")
            .expect("write worker file");
    });
    let worker_hex = store
        .branch_snapshot(agent)
        .expect("query worker branch snapshot")
        .expect("worker branch must be in D6")
        .git_oid
        .to_hex();

    // Main then advances OUTSIDE D6: a new commit on the source is pushed and
    // fetched into the mirror, but nothing imports it into the RefLedger.
    let new_main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(clone.join("main-only.txt"), b"external main advance\n")
            .expect("write external main file");
    });

    // A `LocalWorkspaceStore` sharing the exact CAS and ledger of the test
    // D6 store, so the production `Judge::store_conflict_markers` entry point
    // and the `judge_pushed` helper run against the same state.
    let local = local_d6_for_project(&store, &root, store.project_name());

    // Precondition: the external main is NotInD6 while the worker head is Found.
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &new_main).expect("lookup new main"),
        super::D6SnapshotLookup::NotInD6
    ));
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &worker_hex).expect("lookup worker"),
        super::D6SnapshotLookup::Found(_)
    ));

    // Before the judge main-sync, conflict markers take the D6 path (the worker
    // side is present) and fail closed on the missing external main row.
    let pre_sync = super::Judge::store_conflict_markers(&local, &mirror_s, &new_main, &worker_hex)
        .expect_err("external main missing from D6 must fail before the sync");
    assert!(
        pre_sync.contains("missing from D6 RefLedger") && pre_sync.contains(&new_main),
        "expected the missing-main RefLedger error, got: {pre_sync}"
    );

    // The sync only serves the D6-native path whose candidate head is itself
    // already recorded in D6. A git-only candidate (a raw push fetched into the
    // mirror's private `refs/spawn-integrate/*` namespace, as the database
    // harnesses push) must be a no-op: importing main alone would create a
    // one-sided D6 pair and make `store_conflict_markers` fail closed on the
    // missing head. The external main therefore stays NotInD6.
    super::Judge::sync_judge_main_into_d6(
        local.d6_workspace(),
        &mirror,
        &new_main,
        Some("0000000000000000000000000000000000000000"),
        None,
    )
    .expect("sync for a git-only candidate is a no-op, not an error");
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &new_main).expect("main still absent"),
        super::D6SnapshotLookup::NotInD6
    ));

    // The production shape: the worker head is in D6 and only the external
    // main is missing. The helper `judge_pushed` calls immediately after
    // opening the workspace imports the bare mirror with the same
    // border-adapter pattern as landing.
    super::Judge::sync_judge_main_into_d6(
        local.d6_workspace(),
        &mirror,
        &new_main,
        Some(&worker_hex),
        None,
    )
    .expect("judge main sync imports the external main into D6");

    // The external main is now resolvable in D6 ...
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &new_main).expect("re-lookup new main"),
        super::D6SnapshotLookup::Found(_)
    ));
    // ... and the exact call that failed before now succeeds. The worker and
    // main changes touch disjoint files, so there are no conflict markers.
    let markers = super::Judge::store_conflict_markers(&local, &mirror_s, &new_main, &worker_hex)
        .expect("conflict markers must resolve after the judge main sync");
    assert!(
        markers.is_empty(),
        "disjoint worker/main changes must yield no conflict markers: {markers:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

fn local_d6_for_project(
    store: &TestD6Store,
    root: &std::path::Path,
    project: &str,
) -> spawn_host::LocalWorkspaceStore {
    let ledger_arc: std::sync::Arc<TestBorderLedger> = store.ledger().clone();
    spawn_host::LocalWorkspaceStore::d6(
        project,
        root,
        spawn_host::workspace::D6StoreOptions::new(
            store.store().clone(),
            ledger_arc as spawn_host::DynRefLedger,
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ),
    )
}

fn assert_private_tracking_refs_absent(store: &TestD6Store, project: &str) {
    use spawn_host::RefLedger as _;

    let ledger_refs = store
        .ledger()
        .list_refs(Some(project))
        .expect("list D6 refs after pinned import");
    assert!(
        ledger_refs
            .iter()
            .all(|reference| !reference.name.starts_with("refs/spawn-integrate/")),
        "private tracking refs must never be published to D6: {ledger_refs:?}"
    );
}

fn assert_worker_d6_reads(
    local: &spawn_host::LocalWorkspaceStore,
    mirror_s: &str,
    main: &str,
    worker_hex: &str,
    task: u32,
) {
    let markers = super::Judge::store_conflict_markers(local, mirror_s, main, worker_hex)
        .expect("conflict markers must resolve after importing the remote branch");
    assert!(
        markers.is_empty(),
        "disjoint main/worker changes must yield no conflict markers: {markers:?}"
    );
    let patch_len =
        super::Judge::store_patch_len(local, mirror_s, main, worker_hex, super::MAX_PATCH_BYTES)
            .expect("patch length must resolve after importing the remote branch");
    assert!(patch_len > 0, "worker-only change must have a patch size");

    let landing_message = format!(
        "Remote work (task {task})\n\nThe returned work.\n\nSpawn-Task: {task}\nSpawn-Head: \
         {worker_hex}\n"
    );
    let candidate = super::Judge::d6_landing_candidate(
        local.d6_workspace(),
        main,
        worker_hex,
        &landing_message,
    )
    .expect("landing candidate must resolve after importing the remote branch");
    assert!(
        candidate.is_some(),
        "disjoint main/worker changes must produce a clean landing candidate"
    );
}

fn assert_d6_snapshot_complete<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    rev: &str,
) {
    let snap = d6
        .try_resolve_snapshot(rev)
        .expect("resolve complete snapshot")
        .expect("snapshot row exists");
    let missing = d6
        .store()
        .missing_object(
            &snap.id,
            &snap.tree,
            &mut spawn_host::VerifiedCasObjects::default(),
        )
        .expect("check snapshot content");
    assert_eq!(missing, None, "snapshot {rev} is missing CAS content");
}

/// Real persistent GC needs two zero-grace rounds before deleting an
/// unreachable object. The in-memory test ledger has no PostgreSQL sequence,
/// so the synthetic fence only exercises the production GC entry point.
fn run_test_persistent_gc<L: spawn_host::RefLedger>(d6: &spawn_host::D6Workspace<L>) {
    let binding = spawn_cas::GcFenceBinding {
        db_system_id: "judge-sync-test".to_string(),
        db_oid: 1,
        schema_name: "judge-sync-test".to_string(),
    };
    spawn_host::bind_store_gc_fence(d6.store().as_ref(), &binding).expect("bind test GC fence");
    for round in 1..=2 {
        spawn_host::run_persistent_gc_for_ledger(
            d6.store().as_ref(),
            d6.ledger().as_ref(),
            &binding,
            u64::MAX,
            std::time::Duration::ZERO,
        )
        .unwrap_or_else(|error| panic!("persistent GC round {round}: {error}"));
    }
}

/// The production project key is the mirror path. Give that project a main
/// ledger ref so persistent GC enumerates its mirror directory even when
/// the test's original seed import used the shorter world tag as project.
fn seed_mirror_project_main_ref<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    main_hex: &str,
) {
    use spawn_host::RefLedger as _;

    let project = d6.project_name();
    let has_main = d6
        .ledger()
        .list_refs(Some(project))
        .expect("list mirror project refs")
        .iter()
        .any(|reference| reference.name == "main");
    if has_main {
        return;
    }
    let oid = spawn_cas::GitOid::parse_hex(main_hex).expect("parse main OID");
    let row = d6
        .ledger()
        .get_snapshot_by_oid(&oid)
        .expect("read main row")
        .expect("main row exists");
    d6.ledger()
        .land_main_ref(
            project,
            "main",
            None,
            &row.id,
            None,
            "test mirror-project main root",
        )
        .expect("seed mirror project main ref");
}

/// Push a native worker to the source and run the production fetch into the
/// judge's private tracking namespace, proving no head/tag reaches it.
fn fetch_remote_worker_into_private_tracking(
    base: &std::path::Path,
    source: &str,
    mirror: &std::path::Path,
    agent: &str,
) -> (String, String) {
    use crate::sources::test_git as git;

    let mirror_s = mirror.to_string_lossy().into_owned();
    let tracking_ref = super::integrator_ref(agent);
    let clone = base.join(format!("remote-worker-{}", fastrand_name()));
    let clone_s = clone.to_string_lossy().into_owned();
    git(&["clone", "-q", source, &clone_s]).expect("clone source");
    std::fs::write(
        clone.join("remote-worker-only.txt"),
        b"remote worker work\n",
    )
    .expect("write remote worker file");
    commit_in(&clone_s, "remote worker work");
    let worker_hex = git(&["-C", &clone_s, "rev-parse", "HEAD"]).expect("worker oid");
    let source_worker_ref = format!("refs/heads/spawn/{agent}");
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        source,
        &format!("HEAD:{source_worker_ref}"),
    ])
    .expect("push returned worker to source");

    let fetched = crate::sources::fetch_pushed_into(mirror, source, agent, &tracking_ref)
        .expect("production judge fetch");
    assert_eq!(fetched.as_deref(), Some(worker_hex.as_str()));
    assert_eq!(
        git(&["--git-dir", &mirror_s, "rev-parse", &tracking_ref]).expect("private tracking ref"),
        worker_hex
    );
    let contained = git(&[
        "--git-dir",
        &mirror_s,
        "for-each-ref",
        "--format=%(refname)",
        &format!("--contains={worker_hex}"),
        "refs/heads",
        "refs/tags",
    ])
    .expect("list heads/tags containing worker");
    assert!(
        contained.trim().is_empty(),
        "the production fetch must not create a head/tag reaching the worker: {contained}"
    );
    assert!(
        git(&[
            "--git-dir",
            &mirror_s,
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/spawn/{agent}^{{commit}}"),
        ])
        .is_err(),
        "mirror must not have refs/heads/spawn/{agent}"
    );
    (worker_hex, tracking_ref)
}

/// The symmetric remote-return shape: `main` is already in D6, but the worker
/// head returned by a remote node exists only in the judge's private
/// `refs/spawn-integrate/<agent>` tracking ref and has no RefLedger row. The
/// pinned-commit import must unblock conflict markers, patch sizing, and the
/// D6 landing candidate without publishing that tracking ref to D6.
#[test]
fn judge_sync_imports_missing_remote_branch_for_all_d6_reads() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-branch-sync-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let agent = "agent_worker_objective_18";
    let main = git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("main oid");

    // The production judge fetch puts the worker ONLY in the private
    // tracking ref, not refs/heads/spawn/<agent> in this mirror.
    let (worker_hex, tracking_ref) =
        fetch_remote_worker_into_private_tracking(&base, &source, &mirror, agent);

    let local = local_d6_for_project(&store, &root, store.project_name());

    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &main).expect("lookup main"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &worker_hex).expect("lookup worker"),
        super::D6SnapshotLookup::NotInD6
    ));

    let pre_sync = super::Judge::store_conflict_markers(&local, &mirror_s, &main, &worker_hex)
        .expect_err("missing remote branch must fail before the sync");
    assert!(
        pre_sync.contains("missing from D6 RefLedger") && pre_sync.contains(&worker_hex),
        "expected the missing-worker RefLedger error, got: {pre_sync}"
    );

    super::Judge::sync_judge_main_into_d6(
        local.d6_workspace(),
        &mirror,
        &main,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("judge sync imports the pinned remote branch");

    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &worker_hex).expect("re-lookup worker"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert_private_tracking_refs_absent(&store, store.project_name());
    assert_worker_d6_reads(&local, &mirror_s, &main, &worker_hex, 18);

    let _ = std::fs::remove_dir_all(&base);
}

/// A private tracking commit is a live authorization and GC root while its
/// Git ref exists. Removing its CAS envelope underneath that pin is detected
/// and repaired from the mirror; once the Git pin is deleted, real GC can
/// evict the envelope and a retry must fail closed.
#[test]
fn judge_sync_rehydrates_gc_stranded_branch_then_requires_live_pin() {
    use crate::sources::test_git as git;
    use spawn_host::RefLedger as _;

    let tag = format!("d6-judge-gc-stranded-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let agent = "agent_worker_objective_gc20";
    let main = git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("main oid");
    let (worker, tracking_ref) =
        fetch_remote_worker_into_private_tracking(&base, &source, &mirror, agent);
    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();

    seed_mirror_project_main_ref(d6, &main);
    super::Judge::sync_judge_main_into_d6(d6, &mirror, &main, Some(&worker), Some(&tracking_ref))
        .expect("initial pinned import");
    let worker_oid = spawn_cas::GitOid::parse_hex(&worker).expect("parse worker");
    let worker_row = d6
        .ledger()
        .get_snapshot_by_oid(&worker_oid)
        .expect("read worker row")
        .expect("worker row exists");

    run_test_persistent_gc(d6);
    assert!(
        d6.store().cas().has(&worker_row.id),
        "the live private Git tracking ref must root the worker envelope"
    );
    assert_d6_snapshot_complete(d6, &main);
    assert_d6_snapshot_complete(d6, &worker);
    assert!(
        d6.ledger()
            .get_snapshot(&worker_row.id)
            .expect("read surviving worker row")
            .is_some(),
        "GC must leave the worker's RefLedger row behind"
    );

    assert!(
        d6.store()
            .cas()
            .remove_object(&worker_row.id)
            .expect("remove worker envelope"),
        "the worker envelope must be present before manual removal"
    );
    d6.try_resolve_snapshot(&worker)
        .expect_err("resolution must detect the missing CAS envelope");
    let missing = d6
        .store()
        .missing_object(
            &worker_row.id,
            &worker_row.tree,
            &mut spawn_host::VerifiedCasObjects::default(),
        )
        .expect("typed completeness check");
    assert_eq!(
        missing.as_ref(),
        Some(&worker_row.id),
        "missing commit envelope must identify the worker snapshot"
    );

    super::Judge::sync_judge_main_into_d6(d6, &mirror, &main, Some(&worker), Some(&tracking_ref))
        .expect("live Git tracking ref rehydrates the manually removed snapshot");
    assert_d6_snapshot_complete(d6, &worker);
    assert_private_tracking_refs_absent(&store, &mirror_s);
    assert_worker_d6_reads(&local, &mirror_s, &main, &worker, 20);

    git(&["--git-dir", &mirror_s, "update-ref", "-d", &tracking_ref])
        .expect("remove live private tracking ref");
    run_test_persistent_gc(d6);
    assert!(
        !d6.store().cas().has(&worker_row.id),
        "GC must evict the rehydrated worker without a live pin or D6 ref"
    );
    super::Judge::sync_judge_main_into_d6(d6, &mirror, &main, Some(&worker), Some(&tracking_ref))
        .expect_err("missing CAS content without a Git pin must fail closed");

    let _ = std::fs::remove_dir_all(&base);
}

/// Push `A` then its descendant `B`; the production fetch records only `B` in
/// the judge's private tracking ref. Neither commit is publicly contained.
fn fetch_two_commit_worker(
    base: &std::path::Path,
    source: &str,
    mirror: &std::path::Path,
    agent: &str,
) -> (String, String, String) {
    use crate::sources::test_git as git;

    let mirror_s = mirror.to_string_lossy().into_owned();
    let tracking_ref = super::integrator_ref(agent);
    let clone = base.join(format!("cross-project-worker-{}", fastrand_name()));
    let clone_s = clone.to_string_lossy().into_owned();
    git(&["clone", "-q", source, &clone_s]).expect("clone source");
    std::fs::write(clone.join("ancestor-worker.txt"), b"ancestor\n")
        .expect("write ancestor worker file");
    commit_in(&clone_s, "ancestor worker");
    let a_hex = git(&["-C", &clone_s, "rev-parse", "HEAD"]).expect("A oid");
    std::fs::write(clone.join("descendant-worker.txt"), b"descendant\n")
        .expect("write descendant worker file");
    commit_in(&clone_s, "descendant worker");
    let b_hex = git(&["-C", &clone_s, "rev-parse", "HEAD"]).expect("B oid");
    let source_worker_ref = format!("refs/heads/spawn/{agent}");
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        source,
        &format!("HEAD:{source_worker_ref}"),
    ])
    .expect("push worker B to source");
    let fetched = crate::sources::fetch_pushed_into(mirror, source, agent, &tracking_ref)
        .expect("production judge fetch");
    assert_eq!(fetched.as_deref(), Some(b_hex.as_str()));

    for oid in [&a_hex, &b_hex] {
        let contained = git(&[
            "--git-dir",
            &mirror_s,
            "for-each-ref",
            "--format=%(refname)",
            &format!("--contains={oid}"),
            "refs/heads",
            "refs/tags",
        ])
        .expect("list public refs containing worker");
        assert!(
            contained.trim().is_empty(),
            "unexpected public pin: {contained}"
        );
    }
    assert!(
        git(&[
            "--git-dir",
            &mirror_s,
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/spawn/{agent}^{{commit}}"),
        ])
        .is_err(),
        "mirror must not have refs/heads/spawn/{agent}"
    );
    (a_hex, b_hex, tracking_ref)
}

#[test]
fn judge_sync_tracks_tip_when_ancestor_is_another_projects_snapshot() {
    use crate::sources::test_git as git;
    use spawn_host::RefLedger as _;

    let tag = format!("d6-judge-cross-project-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let agent = "agent_worker_objective_19";
    let main = git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("main oid");
    let (a_hex, b_hex, tracking_ref) = fetch_two_commit_worker(&base, &source, &mirror, agent);
    let a_oid = spawn_cas::GitOid::parse_hex(&a_hex).expect("parse A");

    spawn_host::GitBorderAdapter::new()
        .import_bare_commit(
            store.store(),
            store.ledger().as_ref(),
            "other-project",
            &mirror,
            a_oid,
            "other-project-pin",
        )
        .expect("other project records A");
    let a_row = store
        .ledger()
        .get_snapshot_by_oid(&a_oid)
        .expect("read A row")
        .expect("A row exists");
    assert_eq!(a_row.project, "other-project");

    // The project identifier is the mirror path in production. Seed its main
    // root explicitly: an otherwise untracked mirror directory grants no
    // authority merely because Git refs exist on disk.
    let local = local_d6_for_project(&store, &root, &mirror_s);
    seed_mirror_project_main_ref(local.d6_workspace(), &main);
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(local.d6_workspace(), &main).expect("lookup main"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(local.d6_workspace(), &a_hex).expect("pre-sync A"),
        super::D6SnapshotLookup::NotInD6
    ));

    super::Judge::sync_judge_main_into_d6(
        local.d6_workspace(),
        &mirror,
        &main,
        Some(&a_hex),
        Some(&tracking_ref),
    )
    .expect("sync imports tracking tip B");

    assert!(matches!(
        super::Judge::lookup_d6_snapshot(local.d6_workspace(), &a_hex).expect("post-sync A"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(local.d6_workspace(), &b_hex).expect("post-sync B"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert_private_tracking_refs_absent(&store, &mirror_s);
    assert_worker_d6_reads(&local, &mirror_s, &main, &a_hex, 19);

    let _ = std::fs::remove_dir_all(&base);
}

/// If the supposedly missing branch is not actually in the mirror, the sync
/// is a clean no-op rather than an unrestricted import. An independently
/// unimported main advance acts as a sentinel: it must stay absent from D6,
/// and conflict markers must continue to fail closed on the bogus head.
#[test]
fn judge_sync_bogus_branch_is_a_fail_closed_noop() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-bogus-branch-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main = git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("main oid");
    let advanced_main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(
            clone.join("unrelated-main.txt"),
            b"unrelated main advance\n",
        )
        .expect("write unrelated main file");
    });
    let bogus = "0000000000000000000000000000000000000000";

    let local = local_d6_for_project(&store, &root, store.project_name());

    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &main).expect("lookup main"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &advanced_main)
            .expect("lookup unimported advanced main"),
        super::D6SnapshotLookup::NotInD6
    ));

    super::Judge::sync_judge_main_into_d6(local.d6_workspace(), &mirror, &main, Some(bogus), None)
        .expect("a missing branch in the mirror is a safe no-op");

    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, bogus).expect("lookup bogus branch"),
        super::D6SnapshotLookup::NotInD6
    ));
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &advanced_main)
            .expect("advanced main must remain unimported"),
        super::D6SnapshotLookup::NotInD6
    ));

    let post_sync = super::Judge::store_conflict_markers(&local, &mirror_s, &main, bogus)
        .expect_err("bogus branch must still fail closed after the sync");
    assert!(
        post_sync.contains("missing from D6 RefLedger") && post_sync.contains(bogus),
        "expected the missing-branch RefLedger error, got: {post_sync}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// A real but unpinned/dangling commit object is not authority to import a
/// candidate. With no tracking ref and no head/tag containing it, the sync
/// stays a no-op and conflict markers keep failing closed.
#[test]
fn judge_sync_unpinned_commit_stays_unimported() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-unpinned-branch-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main = git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("main oid");

    let clone = base.join(format!("dangling-worker-{}", fastrand_name()));
    let clone_s = clone.to_string_lossy().into_owned();
    git(&["clone", "-q", &source, &clone_s]).expect("clone source");
    std::fs::write(clone.join("dangling-worker.txt"), b"unpinned work\n")
        .expect("write dangling worker file");
    commit_in(&clone_s, "dangling worker");
    let worker_hex = git(&["-C", &clone_s, "rev-parse", "HEAD"]).expect("worker oid");

    // Push the object into the mirror under a temporary private ref, then
    // delete that ref without pruning: the commit remains physically present
    // but no live ref reaches it.
    let temporary_ref = "refs/spawn-integrate/unpinned-test";
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        &mirror_s,
        &format!("HEAD:{temporary_ref}"),
    ])
    .expect("push temporary worker ref");
    git(&["--git-dir", &mirror_s, "update-ref", "-d", temporary_ref])
        .expect("delete temporary worker ref");

    assert!(
        super::Judge::rev_object_is_commit(&mirror, &worker_hex)
            .expect("probe dangling commit object"),
        "the commit object must remain in the mirror"
    );
    let contained = git(&[
        "--git-dir",
        &mirror_s,
        "for-each-ref",
        "--format=%(refname)",
        &format!("--contains={worker_hex}"),
        "refs/heads",
        "refs/tags",
    ])
    .expect("list heads/tags containing dangling worker");
    assert!(
        contained.trim().is_empty(),
        "dangling worker must not be reached by a head/tag: {contained}"
    );

    let local = local_d6_for_project(&store, &root, store.project_name());

    super::Judge::sync_judge_main_into_d6(
        local.d6_workspace(),
        &mirror,
        &main,
        Some(&worker_hex),
        None,
    )
    .expect("an unpinned commit is a safe no-op");
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(&store, &worker_hex).expect("lookup dangling worker"),
        super::D6SnapshotLookup::NotInD6
    ));

    let error = super::Judge::store_conflict_markers(&local, &mirror_s, &main, &worker_hex)
        .expect_err("unpinned worker must still fail closed");
    assert!(
        error.contains("missing from D6 RefLedger") && error.contains(&worker_hex),
        "expected the missing-worker RefLedger error, got: {error}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Ledger/authorization failures must remain Err: a missing CAS row is the
/// only state the judge sync may repair from its mirror pin.
#[test]
fn judge_side_ledger_errors_are_not_missing_cas_states() {
    let tmp = ancestor_cas_tmp_dir();
    let cas = std::sync::Arc::new(
        spawn_host::CasMerkleStore::open(tmp.join("cas")).expect("open judge ledger-error cas"),
    );
    let ledger = CountingLedger::new();
    let d6 = ancestor_d6(&tmp, "judge-ledger-errors", cas, ledger.clone());
    let mut verified = std::collections::HashSet::new();
    let mut complete = spawn_host::VerifiedCasObjects::default();

    ledger.fail_oid_lookup(true);
    let oid = "a".repeat(40);
    let Err(error) = super::Judge::lookup_judge_d6_side(&d6, &oid, &mut verified, &mut complete)
    else {
        panic!("OID ledger outage must propagate")
    };
    assert!(
        error.contains("injected get_snapshot_by_oid outage"),
        "unexpected error: {error}"
    );
    assert!(
        !error.contains("missing CAS object"),
        "ledger outage was reclassified as missing CAS: {error}"
    );

    ledger.fail_oid_lookup(false);
    ledger.fail_list_refs(true);
    let Err(error) = super::Judge::lookup_judge_d6_side(&d6, "main", &mut verified, &mut complete)
    else {
        panic!("ref-list ledger outage must propagate")
    };
    assert!(
        error.contains("injected list_refs outage"),
        "unexpected error: {error}"
    );
    assert!(
        !error.contains("missing CAS object"),
        "ref-list outage was reclassified as missing CAS: {error}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

/// An annotated tag pins its peeled commit, and a captured public tip is
/// still imported exactly when the tag moves before the full-repo import.
#[test]
fn judge_public_ref_pin_uses_peeled_tip_and_imports_captured_oid() {
    use crate::sources::test_git as git;

    for inject_ref_mismatch in [false, true] {
        let tag = format!(
            "d6-judge-public-pin-{}-{}",
            fastrand_name(),
            inject_ref_mismatch
        );
        let (base, source, root, mirror, store) = world(&tag);
        let mirror_s = mirror.to_string_lossy().into_owned();
        let agent = "agent_public_pin_22";
        let main =
            git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("main oid");
        let (worker, tracking_ref) =
            fetch_remote_worker_into_private_tracking(&base, &source, &mirror, agent);
        git(&["--git-dir", &mirror_s, "update-ref", "-d", &tracking_ref])
            .expect("hide worker behind only the annotated tag");
        let tag_name = "judge-public-pin";
        let tag_ref = "refs/tags/judge-public-pin";
        git(&[
            "--git-dir",
            &mirror_s,
            "tag",
            "-a",
            tag_name,
            "-m",
            "judge public pin",
            &worker,
        ])
        .expect("create annotated worker tag");

        let pinned = match super::Judge::pinned_judge_branch_ref(&mirror, &worker, None)
            .expect("find annotated public pin")
        {
            Some(super::JudgeBranchPin::PublicRef { ref_name, tip_oid }) => {
                assert_eq!(ref_name, tag_ref);
                assert_eq!(tip_oid.to_hex(), worker);
                super::JudgeBranchPin::PublicRef { ref_name, tip_oid }
            }
            Some(super::JudgeBranchPin::TrackingRef { .. }) => {
                panic!("tracking ref was deleted")
            }
            None => panic!("annotated tag must reach the worker"),
        };

        // Move the tag to unrelated main after capturing the old peeled tip.
        // The full-repo report now names only main for this tag, so the exact
        // worker OID fallback is required. The second pass injects the same
        // `OidMismatch { what: "ref" }` failure from publication itself.
        git(&[
            "--git-dir",
            &mirror_s,
            "tag",
            "-f",
            "-a",
            tag_name,
            "-m",
            "moved judge public pin",
            &main,
        ])
        .expect("move annotated tag");
        let ledger = CountingLedger::wrapping(store.ledger().clone());
        let local = spawn_host::LocalWorkspaceStore::d6(
            &mirror_s,
            &root,
            spawn_host::workspace::D6StoreOptions::new(
                store.store().clone(),
                ledger.clone() as spawn_host::DynRefLedger,
                spawn_host::DEFAULT_MAX_FILE_BYTES,
            ),
        );
        if inject_ref_mismatch {
            ledger.fail_next_ref_publish();
        }
        super::Judge::import_pinned_judge_branch(local.d6_workspace(), &mirror, &worker, pinned)
            .unwrap_or_else(|error| {
                panic!("inject_ref_mismatch={inject_ref_mismatch}: import captured tip: {error}")
            });
        assert!(
            !ledger.take_ref_publish_failure(),
            "inject_ref_mismatch={inject_ref_mismatch}: full import did not hit the injected \
             ref-publication failure"
        );
        assert!(matches!(
            super::Judge::lookup_d6_snapshot(local.d6_workspace(), &worker)
                .expect("resolve captured worker"),
            super::D6SnapshotLookup::Found(_)
        ));
        assert_d6_snapshot_complete(local.d6_workspace(), &worker);

        let _ = std::fs::remove_dir_all(&base);
    }
}

fn native_test_tree_with_file(
    store: &spawn_host::CasMerkleStore,
    base: &spawn_cas::Digest,
    name: &[u8],
    contents: &[u8],
) -> spawn_cas::Digest {
    let (blob, size) = store
        .put_bytes_blob(contents)
        .expect("put native test blob");
    store
        .apply_mutations(
            base,
            &[spawn_cas::TreeMutation::Upsert {
                path: vec![name.to_vec()],
                kind: spawn_cas::TreeEntryKind::File,
                id: blob.as_bytes(),
                size,
            }],
        )
        .expect("apply native test file")
}

fn put_native_test_commit(
    store: &spawn_host::CasMerkleStore,
    tree: spawn_cas::Digest,
    parents: Vec<spawn_cas::Digest>,
    parent_oids: &[spawn_cas::GitOid],
    message: &str,
    at_ms: i64,
) -> (spawn_cas::Digest, spawn_cas::GitOid) {
    use spawn_cas::{CommitActor, CommitIntent, CommitOrigin, CommitV2, WorkBoundary, WorkChange};

    let commit = CommitV2 {
        tree,
        parents,
        at_ms,
        actor: CommitActor::Agent {
            id: "agent-native-gc".to_string(),
            execution_id: None,
            model_label: None,
            preset_id: None,
        },
        intent: CommitIntent {
            origin: CommitOrigin::Work {
                change: WorkChange::Edit,
                boundary: WorkBoundary::Checkpoint,
            },
            task_id: Some(502),
            transcript_ref: None,
            message: message.to_string(),
        },
        git_compat_body: None,
    };
    let id = store
        .cas()
        .put_commit_v2(&commit)
        .expect("put native commit-v2");
    let git_oid = store
        .project_commit_object_oid(&spawn_cas::CommitObject::V2(commit), parent_oids)
        .expect("project native git oid");
    (id, git_oid)
}

struct NativeJudgePair {
    ancestor_snapshot: spawn_cas::Digest,
    ancestor_git_oid: spawn_cas::GitOid,
    worker_snapshot: spawn_cas::Digest,
    worker_git_oid: spawn_cas::GitOid,
}

fn seed_native_judge_ancestor_a(
    store: &TestD6Store,
    main_row: &spawn_host::LedgerSnapshot,
) -> (spawn_cas::Digest, spawn_cas::GitOid, spawn_cas::Digest) {
    use spawn_host::RefLedger as _;

    let tree_a = native_test_tree_with_file(
        store.store(),
        &main_row.tree,
        b"native-ancestor.txt",
        b"native ancestor\n",
    );
    let (ancestor_snapshot, ancestor_git_oid) = put_native_test_commit(
        store.store(),
        tree_a.clone(),
        vec![main_row.id.clone()],
        &[main_row.git_oid],
        "native ancestor A",
        1_700_000_100_000,
    );
    store
        .ledger()
        .record_snapshot(
            &ancestor_snapshot,
            &ancestor_git_oid,
            &tree_a,
            std::slice::from_ref(&main_row.id),
            "other-project",
            1_700_000_100_000,
        )
        .expect("record other-project native A without a ref");
    (ancestor_snapshot, ancestor_git_oid, tree_a)
}

fn seed_native_judge_pair(
    store: &TestD6Store,
    main_row: &spawn_host::LedgerSnapshot,
    mirror_s: &str,
) -> NativeJudgePair {
    use spawn_host::RefLedger as _;

    let (ancestor_snapshot, ancestor_git_oid, tree_a) =
        seed_native_judge_ancestor_a(store, main_row);

    let tree_b = native_test_tree_with_file(
        store.store(),
        &tree_a,
        b"native-worker.txt",
        b"native worker\n",
    );
    let (worker_snapshot, worker_git_oid) = put_native_test_commit(
        store.store(),
        tree_b.clone(),
        vec![ancestor_snapshot.clone()],
        &[ancestor_git_oid],
        "native worker B",
        1_700_000_200_000,
    );
    store
        .ledger()
        .record_snapshot(
            &worker_snapshot,
            &worker_git_oid,
            &tree_b,
            std::slice::from_ref(&ancestor_snapshot),
            mirror_s,
            1_700_000_200_000,
        )
        .expect("record worker native B without a D6 ref");

    NativeJudgePair {
        ancestor_snapshot,
        ancestor_git_oid,
        worker_snapshot,
        worker_git_oid,
    }
}

/// With zero D6 refs for the mirror project, a live annotated tag still roots
/// its native commits and reused cross-project ancestor. Once a loose tag
/// supersedes the packed tag, the stale packed peel must neither authorize
/// that ancestor nor keep it alive under GC.
#[test]
fn judge_annotated_tag_roots_zero_ref_project_without_stale_packed_peel() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-tag-gc-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let _ = source;
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_row = store
        .main_snapshot()
        .expect("read main row")
        .expect("main snapshot exists");
    let pair = seed_native_judge_pair(&store, &main_row, &mirror_s);
    let ancestor_hex = pair.ancestor_git_oid.to_hex();
    let worker_hex = pair.worker_git_oid.to_hex();

    let tracking_ref = super::integrator_ref("agent_native_tag_gc_25");
    spawn_host::GitBorderAdapter::new()
        .export_refs(
            store.store(),
            Some(store.ledger().as_ref()),
            &mirror,
            &[spawn_host::BorderRefTarget {
                git_ref: tracking_ref.clone(),
                snapshot: pair.worker_snapshot.clone(),
            }],
        )
        .expect("export native A/B to a temporary tracking ref");
    let tag_name = "native-gc-moving";
    git(&[
        "--git-dir",
        &mirror_s,
        "tag",
        "-a",
        tag_name,
        "-m",
        "native GC worker",
        &worker_hex,
    ])
    .expect("create annotated worker tag");
    git(&["--git-dir", &mirror_s, "update-ref", "-d", &tracking_ref])
        .expect("leave only the annotated tag as the worker root");

    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    assert!(
        d6.ledger()
            .list_refs(Some(&mirror_s))
            .expect("list zero D6 refs")
            .is_empty(),
        "this regression must not seed a fake D6 main ref"
    );
    assert!(
        d6.try_resolve_authorized_snapshot(&ancestor_hex)
            .expect("authorize A through the live tag")
            .is_some(),
        "the annotated tag must reach cross-project A"
    );
    run_test_persistent_gc(d6);
    for (label, id) in [("A", &pair.ancestor_snapshot), ("B", &pair.worker_snapshot)] {
        assert!(
            d6.store().cas().has(id),
            "native {label} must survive GC through the annotated tag with zero D6 refs"
        );
    }

    git(&["--git-dir", &mirror_s, "pack-refs", "--all"]).expect("pack the worker tag");
    let main_hex = main_row.git_oid.to_hex();
    git(&[
        "--git-dir",
        &mirror_s,
        "tag",
        "-f",
        "-a",
        tag_name,
        "-m",
        "moved native GC tag",
        &main_hex,
    ])
    .expect("supersede the packed tag with a loose tag at main");
    let packed = std::fs::read_to_string(mirror.join("packed-refs"))
        .expect("read packed refs after loose movement");
    assert!(
        packed.contains(&format!("^{worker_hex}")),
        "setup must retain the stale packed peeled worker OID: {packed}"
    );
    assert!(
        d6.try_resolve_authorized_snapshot(&ancestor_hex)
            .expect("check A after loose tag movement")
            .is_none(),
        "a stale packed peel must not authorize cross-project A"
    );
    run_test_persistent_gc(d6);
    for (label, id) in [("A", &pair.ancestor_snapshot), ("B", &pair.worker_snapshot)] {
        assert!(
            !d6.store().cas().has(id),
            "native {label} must not be rooted by the superseded packed peel"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

/// Native v2 commits have no private D6 ref. Their live Git tracking tip B
/// and reused other-project ancestor A must nevertheless be persistent-GC
/// roots, and all divergent-conflict/patch/landing reads must pass.
#[test]
fn judge_native_mirror_refs_root_cross_project_ancestors_in_gc() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-native-gc-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let _ = source;
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_row = store
        .main_snapshot()
        .expect("read main row")
        .expect("main snapshot exists");

    let pair = seed_native_judge_pair(&store, &main_row, &mirror_s);

    let tracking_ref = super::integrator_ref("agent_native_gc_23");
    let export = spawn_host::GitBorderAdapter::new()
        .export_refs(
            store.store(),
            Some(store.ledger().as_ref()),
            &mirror,
            &[spawn_host::BorderRefTarget {
                git_ref: tracking_ref.clone(),
                snapshot: pair.worker_snapshot.clone(),
            }],
        )
        .expect("export native A/B only to the private Git tracking ref");
    assert_eq!(
        export.refs.get(&tracking_ref).copied(),
        Some(pair.worker_git_oid)
    );
    let ancestor_hex = pair.ancestor_git_oid.to_hex();
    let worker_hex = pair.worker_git_oid.to_hex();
    assert_eq!(
        git(&["--git-dir", &mirror_s, "rev-parse", &tracking_ref]).expect("tracking tip"),
        worker_hex
    );

    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    let main_hex = main_row.git_oid.to_hex();
    assert!(
        d6.ledger()
            .list_refs(Some(&mirror_s))
            .expect("list mirror-project refs")
            .is_empty(),
        "this regression must discover the project from snapshot rows, not a fake D6 main ref"
    );
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("complete native pair needs no import");
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(d6, &ancestor_hex)
            .expect("authorized other-project native A"),
        super::D6SnapshotLookup::Found(_)
    ));
    run_test_persistent_gc(d6);
    for (label, id) in [("A", &pair.ancestor_snapshot), ("B", &pair.worker_snapshot)] {
        assert!(
            d6.store().cas().has(id),
            "native {label} must survive GC through the live mirror tracking ref"
        );
    }

    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("retry with all native objects present");
    assert_private_tracking_refs_absent(&store, &mirror_s);
    assert_worker_d6_reads(&local, &mirror_s, &main_hex, &worker_hex, 23);

    git(&["--git-dir", &mirror_s, "update-ref", "-d", &tracking_ref])
        .expect("delete native tracking pin");
    run_test_persistent_gc(d6);
    for (label, id) in [("A", &pair.ancestor_snapshot), ("B", &pair.worker_snapshot)] {
        assert!(
            !d6.store().cas().has(id),
            "unpinned native {label} must be evicted after the Git ref is deleted"
        );
    }
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect_err("evicted native B without a live pin must fail closed");

    let _ = std::fs::remove_dir_all(&base);
}

fn judge_missing_object_error<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    rev: &str,
) -> String {
    let mut verified = std::collections::HashSet::new();
    let mut complete = spawn_host::VerifiedCasObjects::default();
    match super::Judge::lookup_judge_d6_side(d6, rev, &mut verified, &mut complete)
        .expect("CAS damage is a repairable state, not a ledger error")
    {
        super::JudgeD6Side::MissingCasObject(error) => error,
        super::JudgeD6Side::FoundComplete(_) => panic!("damaged CAS object was not detected"),
        super::JudgeD6Side::NotInD6 => panic!("recorded snapshot must remain authorized"),
    }
}

fn corrupt_descendant_worker_blob<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    b_row: &spawn_host::LedgerSnapshot,
) -> spawn_cas::Digest {
    let leaves = d6
        .store()
        .flatten_tree(&b_row.tree)
        .expect("flatten B tree");
    let blob = leaves
        .get(b"descendant-worker.txt".as_slice())
        .and_then(spawn_cas::TreeEntry::digest)
        .expect("descendant worker blob");
    let blob_path = d6.store().cas().object_path(&blob);
    std::fs::remove_file(&blob_path).expect("remove read-only blob before corruption");
    std::fs::write(&blob_path, b"not the worker blob").expect("plant corrupt blob");
    blob
}

fn authorized_judge_snapshot<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    rev: &str,
    role: &str,
) -> spawn_host::LedgerSnapshot {
    let oid = spawn_cas::GitOid::parse_hex(rev).expect("parse snapshot OID");
    let raw = d6
        .ledger()
        .get_snapshot_by_oid(&oid)
        .expect("raw ledger lookup");
    d6.try_resolve_authorized_snapshot(rev)
        .expect("resolve authorized snapshot")
        .unwrap_or_else(|| {
            panic!(
                "{role} snapshot is absent or unauthorized for project {}: {raw:?}",
                d6.project_name()
            )
        })
}

fn first_parent_snapshot_id<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    b_row: &spawn_host::LedgerSnapshot,
) -> spawn_cas::Digest {
    let b_commit = d6
        .store()
        .cas()
        .get_commit_object(&b_row.id)
        .expect("read B commit");
    b_commit
        .parents()
        .first()
        .expect("B has ancestor A")
        .clone()
}

fn assert_missing_ancestor_walk_is_atomic<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    b_hex: &str,
    a_id: &spawn_cas::Digest,
    verified_commits: &mut std::collections::HashSet<spawn_cas::Digest>,
    complete_objects: &mut spawn_host::VerifiedCasObjects,
) {
    for attempt in 1..=2 {
        let error =
            match super::Judge::lookup_judge_d6_side(d6, b_hex, verified_commits, complete_objects)
                .expect("missing ancestor is a repairable state")
            {
                super::JudgeD6Side::MissingCasObject(error) => error,
                super::JudgeD6Side::FoundComplete(_) => {
                    panic!("attempt {attempt}: missing ancestor A was skipped")
                }
                super::JudgeD6Side::NotInD6 => panic!("recorded B must remain authorized"),
            };
        assert!(
            error.contains(&a_id.to_string()),
            "attempt {attempt}: missing-ancestor report should name A {a_id}: {error}"
        );
        assert!(
            verified_commits.is_empty(),
            "failed DAG walk must not publish any verified commit (attempt {attempt})"
        );
    }
}

fn assert_repaired_judge_dag_accepted<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    b_hex: &str,
    b_id: &spawn_cas::Digest,
    a_id: &spawn_cas::Digest,
    verified_commits: &mut std::collections::HashSet<spawn_cas::Digest>,
    complete_objects: &mut spawn_host::VerifiedCasObjects,
) {
    let repaired =
        super::Judge::lookup_judge_d6_side(d6, b_hex, verified_commits, complete_objects)
            .expect("repaired lookup");
    assert!(
        matches!(repaired, super::JudgeD6Side::FoundComplete(_)),
        "the same shared verification state must accept B after repair"
    );
    assert!(verified_commits.contains(b_id));
    assert!(verified_commits.contains(a_id));
}

/// A corrupted regular blob and a missing ancestor envelope are both
/// repairable from the live tracking tip. The repaired ancestor is then the
/// merge base for a genuinely divergent main/worker landing candidate.
#[test]
fn judge_sync_repairs_corrupt_blob_and_missing_merge_ancestor() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-corrupt-repair-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let initial_main =
        git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("initial main");
    let (_a_hex, b_hex, tracking_ref) =
        fetch_two_commit_worker(&base, &source, &mirror, "agent_corrupt_repair_24");
    // Advance main only after branching A/B, so the later merge has two
    // divergent sides and must walk the repaired ancestor A.
    let advanced_main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(clone.join("divergent-main.txt"), b"divergent main\n")
            .expect("write divergent main file");
    });

    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    // Keep initial main legitimately authorized after the mirror advances;
    // stale packed-refs entries are deliberately no longer roots.
    seed_mirror_project_main_ref(d6, &initial_main);
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &initial_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("initial worker import with the originally recorded main");
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &advanced_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("import advanced main after the worker is recorded");

    let b_row = authorized_judge_snapshot(d6, &b_hex, "B");
    let a_id = first_parent_snapshot_id(d6, &b_row);
    let blob = corrupt_descendant_worker_blob(d6, &b_row);

    let error = judge_missing_object_error(d6, &b_hex);
    assert!(
        error.contains(&blob.to_string()),
        "missing-object report should name the corrupt blob {blob}: {error}"
    );
    assert!(
        !d6.store().cas().has(&blob),
        "verified streaming must remove the damaged regular object"
    );

    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &advanced_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("live pin repairs the corrupt blob");
    assert_d6_snapshot_complete(d6, &b_hex);

    assert!(
        d6.store()
            .cas()
            .remove_object(&a_id)
            .expect("remove ancestor envelope"),
        "ancestor A must be present before removal"
    );
    let mut verified_commits = std::collections::HashSet::new();
    let mut complete_objects = spawn_host::VerifiedCasObjects::default();
    assert_missing_ancestor_walk_is_atomic(
        d6,
        &b_hex,
        &a_id,
        &mut verified_commits,
        &mut complete_objects,
    );

    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &advanced_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("live pin repairs missing ancestor A");
    d6.store()
        .cas()
        .get_commit_object(&a_id)
        .expect("ancestor A envelope restored");
    assert_repaired_judge_dag_accepted(
        d6,
        &b_hex,
        &b_row.id,
        &a_id,
        &mut verified_commits,
        &mut complete_objects,
    );
    assert_worker_d6_reads(&local, &mirror_s, &advanced_main, &b_hex, 24);
    assert!(
        initial_main != advanced_main,
        "test setup must keep the original main available as the merge base ancestor"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// The single merge base's tree is needed by the landing merge even when both
/// tip snapshots verify. Losing it forces both imports; an empty mirror still
/// fails closed after rechecking, while the real mirror restores the tree.
#[test]
fn judge_sync_repairs_missing_merge_base_tree_or_fails_closed() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-base-tree-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let initial_main =
        git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"]).expect("initial main");
    let (_a_hex, b_hex, tracking_ref) =
        fetch_two_commit_worker(&base, &source, &mirror, "agent_base_tree_26");
    let advanced_main = main_moves(&base, &source, &mirror, |clone| {
        std::fs::write(clone.join("base-tree-main.txt"), b"main advance\n")
            .expect("write divergent main file");
    });

    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    seed_mirror_project_main_ref(d6, &initial_main);
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &initial_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("initial worker import");
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &advanced_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("advanced main import");

    let initial_row = authorized_judge_snapshot(d6, &initial_main, "initial main");
    let advanced_row = authorized_judge_snapshot(d6, &advanced_main, "advanced main");
    let b_row = authorized_judge_snapshot(d6, &b_hex, "B");
    let base_id =
        spawn_host::merkle_merge::find_single_merge_base(d6.store(), &advanced_row.id, &b_row.id)
            .expect("single merge base");
    assert_eq!(base_id, initial_row.id, "initial main is the merge base");

    assert!(
        d6.store()
            .cas()
            .remove_object(&initial_row.tree)
            .expect("remove merge-base tree"),
        "merge-base tree must be present before removal"
    );
    let mut complete_objects = spawn_host::VerifiedCasObjects::default();
    let missing = super::Judge::missing_judge_merge_base(
        d6,
        &advanced_row.id,
        &b_row.id,
        &mut complete_objects,
    )
    .expect("detect missing merge-base tree");
    assert_eq!(
        missing.as_deref(),
        Some(initial_row.tree.to_string().as_str())
    );

    let empty_mirror = base.join("empty-bare-mirror.git");
    let empty_s = empty_mirror.to_string_lossy().into_owned();
    git(&["init", "-q", "--bare", &empty_s]).expect("create empty bare mirror");
    let error = super::Judge::sync_judge_main_into_d6(
        d6,
        &empty_mirror,
        &advanced_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect_err("an empty mirror cannot restore the merge-base tree");
    assert!(
        error.contains("still missing after import"),
        "post-import merge-base recheck must fail closed: {error}"
    );

    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &advanced_main,
        Some(&b_hex),
        Some(&tracking_ref),
    )
    .expect("real mirror repairs the merge-base tree");
    let mut complete_objects = spawn_host::VerifiedCasObjects::default();
    let missing = super::Judge::missing_judge_merge_base(
        d6,
        &advanced_row.id,
        &b_row.id,
        &mut complete_objects,
    )
    .expect("recheck repaired merge base");
    assert_eq!(missing, None, "merge-base content must be complete");
    assert_worker_d6_reads(&local, &mirror_s, &advanced_main, &b_hex, 26);

    let _ = std::fs::remove_dir_all(&base);
}

/// Git execution and repository corruption are errors, not evidence that an
/// object/ref is absent and certainly not a successful no-op.
#[test]
fn judge_broken_mirror_git_errors_propagate() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-broken-mirror-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main = git(&["--git-dir", &mirror_s, "rev-parse", "HEAD"]).expect("main oid");
    let local = local_d6_for_project(&store, &root, store.project_name());

    let broken = base.join("broken-mirror.git");
    let broken_s = broken.to_string_lossy().into_owned();
    git(&["clone", "-q", "--bare", &source, &broken_s]).expect("clone bare mirror");
    let config_path = broken.join("config");
    let mut config = std::fs::read_to_string(&config_path).expect("read git config");
    config.push_str("\n[core]\n\trepositoryformatversion = 99\n");
    std::fs::write(&config_path, config).expect("make Git reject the repository");

    let error = super::Judge::import_missing_main(local.d6_workspace(), &broken, &main)
        .expect_err("broken mirror must fail main resolution");
    assert!(error.contains("resolve judge d6 sync main"), "{error}");
    assert!(error.contains("failed with"), "{error}");

    let error = super::Judge::rev_object_is_commit(&broken, &main)
        .expect_err("broken mirror must fail object type lookup");
    assert!(error.contains("git cat-file -t"), "{error}");

    let error = super::Judge::pinned_judge_branch_ref(&broken, &main, Some("refs/tracking/agent"))
        .err()
        .expect("broken tracking ref lookup must fail");
    assert!(error.contains("resolve judge tracking ref"), "{error}");

    let error = super::Judge::pinned_judge_branch_ref(&broken, &main, None)
        .err()
        .expect("broken public-ref enumeration must fail");
    assert!(error.contains("find a head or tag containing"), "{error}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn judge_broken_alternates_are_not_clean_absence() {
    use crate::sources::test_git as git;

    let tag = format!("d6-judge-alternates-{}", fastrand_name());
    let (base, _source, _root, mirror, _store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let oid = git(&["--git-dir", &mirror_s, "rev-parse", "HEAD"]).expect("main oid");
    let info = mirror.join("objects/info");
    std::fs::create_dir_all(&info).expect("create objects/info");
    let missing = base.join("missing-alternate-objects");
    std::fs::write(info.join("alternates"), format!("{}\n", missing.display()))
        .expect("plant nonexistent alternate object directory");

    let error = super::Judge::rev_object_is_commit(&mirror, &oid)
        .expect_err("an alternates error must not be reported as absent");
    assert!(error.contains("object directory"), "{error}");

    let _ = std::fs::remove_dir_all(&base);
}

fn seed_nested_outer_only_ref(
    store: &TestD6Store,
    mirror: &std::path::Path,
    mirror_s: &str,
    pair: &NativeJudgePair,
    tracking_ref: &str,
) {
    use crate::sources::test_git as git;

    let worker_hex = pair.worker_git_oid.to_hex();
    spawn_host::GitBorderAdapter::new()
        .export_refs(
            store.store(),
            Some(store.ledger().as_ref()),
            mirror,
            &[spawn_host::BorderRefTarget {
                git_ref: tracking_ref.to_string(),
                snapshot: pair.worker_snapshot.clone(),
            }],
        )
        .expect("export native pair");
    git(&[
        "--git-dir",
        mirror_s,
        "tag",
        "-a",
        "nested-inner",
        "-m",
        "inner tag",
        &worker_hex,
    ])
    .expect("create inner tag");
    let inner_hex = git(&["--git-dir", mirror_s, "rev-parse", "refs/tags/nested-inner"])
        .expect("inner tag oid");
    git(&[
        "--git-dir",
        mirror_s,
        "tag",
        "-a",
        "nested-outer",
        "-m",
        "outer tag",
        &inner_hex,
    ])
    .expect("create outer tag");
    for reference in ["refs/tags/nested-inner", tracking_ref, "refs/heads/main"] {
        git(&["--git-dir", mirror_s, "update-ref", "-d", reference])
            .expect("leave outer tag as the only live ref");
    }
}

#[test]
fn judge_nested_annotated_tag_roots_gc_and_repairs_missing_worker_commit() {
    let tag = format!("d6-judge-nested-tag-{}", fastrand_name());
    let (base, _source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_row = store
        .main_snapshot()
        .expect("read main row")
        .expect("main snapshot exists");
    let pair = seed_native_judge_pair(&store, &main_row, &mirror_s);
    let ancestor_hex = pair.ancestor_git_oid.to_hex();
    let worker_hex = pair.worker_git_oid.to_hex();
    let tracking_ref = super::integrator_ref("agent_nested_tag_r7");
    seed_nested_outer_only_ref(&store, &mirror, &mirror_s, &pair, &tracking_ref);

    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    match super::Judge::pinned_judge_branch_ref(&mirror, &worker_hex, None)
        .expect("resolve nested public pin")
    {
        Some(super::JudgeBranchPin::PublicRef { ref_name, tip_oid }) => {
            assert_eq!(ref_name, "refs/tags/nested-outer");
            assert_eq!(tip_oid.to_hex(), worker_hex);
        }
        Some(super::JudgeBranchPin::TrackingRef { .. }) => {
            panic!("tracking ref was deleted; expected outer public tag")
        }
        None => panic!("nested outer tag must reach the worker"),
    }
    assert!(
        d6.try_resolve_authorized_snapshot(&ancestor_hex)
            .expect("authorize ancestor through nested tag")
            .is_some()
    );
    run_test_persistent_gc(d6);
    for (label, id) in [("A", &pair.ancestor_snapshot), ("B", &pair.worker_snapshot)] {
        assert!(
            d6.store().cas().has(id),
            "native {label} must survive GC through the nested tag"
        );
    }

    let worker_row = authorized_judge_snapshot(d6, &worker_hex, "worker");
    let leaves = d6
        .store()
        .flatten_tree(&worker_row.tree)
        .expect("read worker tree before removing a blob");
    let worker_blob = leaves
        .get(b"native-worker.txt".as_slice())
        .and_then(spawn_cas::TreeEntry::digest)
        .expect("native worker blob");
    let worker_object = d6.store().cas().object_path(&worker_blob);
    std::fs::remove_file(worker_object).expect("remove worker blob");
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_row.git_oid.to_hex(),
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("nested tag must support exact worker reimport");
    assert!(matches!(
        super::Judge::lookup_d6_snapshot(d6, &worker_hex).expect("resolve reimported worker"),
        super::D6SnapshotLookup::Found(_)
    ));
    assert_d6_snapshot_complete(d6, &worker_hex);
    assert_private_tracking_refs_absent(&store, &mirror_s);

    let _ = std::fs::remove_dir_all(&base);
}

fn fetch_large_blob_worker(
    base: &std::path::Path,
    source: &str,
    mirror: &std::path::Path,
    bytes: &[u8],
) -> (String, String) {
    use crate::sources::test_git as git;

    let agent = format!("agent_chunk_repair_{}", fastrand_name());
    let clone = base.join(format!("large-worker-{}", fastrand_name()));
    let clone_s = clone.to_string_lossy().into_owned();
    git(&["clone", "-q", source, &clone_s]).expect("clone source");
    std::fs::write(clone.join("big.bin"), bytes).expect("write large blob");
    commit_in(&clone_s, "large blob worker");
    let worker = git(&["-C", &clone_s, "rev-parse", "HEAD"]).expect("worker oid");
    let source_ref = format!("refs/heads/spawn/{agent}");
    git(&[
        "-C",
        &clone_s,
        "push",
        "-q",
        source,
        &format!("HEAD:{source_ref}"),
    ])
    .expect("push large worker");
    let tracking = super::integrator_ref(&agent);
    let fetched = crate::sources::fetch_pushed_into(mirror, source, &agent, &tracking)
        .expect("fetch large worker");
    assert_eq!(fetched.as_deref(), Some(worker.as_str()));
    (worker, tracking)
}

fn corrupt_worker_chunk<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    row: &spawn_host::LedgerSnapshot,
    oversized: bool,
    later: bool,
) -> (spawn_cas::Digest, spawn_cas::Digest) {
    let leaves = d6.store().flatten_tree(&row.tree).expect("flatten worker");
    let blob = leaves
        .get(b"big.bin".as_slice())
        .and_then(spawn_cas::TreeEntry::digest)
        .expect("large worker blob");
    let index = d6
        .store()
        .cas()
        .read_chunk_index(&blob)
        .expect("read blob chunk index");
    let first_id = &index.chunks[0].id;
    let chunk = if later {
        index
            .chunks
            .iter()
            .rev()
            .find(|chunk| chunk.len > 1 && &chunk.id != first_id)
    } else {
        index.chunks.iter().find(|chunk| chunk.len > 1)
    }
    .expect("corruptible chunk");
    let path = d6.store().cas().object_path(&chunk.id);
    let mut damaged = std::fs::read(&path).expect("read original chunk");
    assert_eq!(damaged.len(), chunk.len as usize);
    if oversized {
        damaged.push(0xa5);
    } else {
        damaged[0] ^= 0xff;
    }
    std::fs::remove_file(&path).expect("remove read-only chunk before corruption");
    std::fs::write(&path, damaged).expect("plant damaged chunk");
    (blob, chunk.id.clone())
}

fn damage_worker_blob_for_repair<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    row: &spawn_host::LedgerSnapshot,
    oversized: bool,
    missing_index: bool,
    missing_first: bool,
) -> (spawn_cas::Digest, spawn_cas::Digest) {
    let (blob, corrupt_chunk) = corrupt_worker_chunk(d6, row, oversized, missing_first);
    if missing_first {
        let index = d6
            .store()
            .cas()
            .read_chunk_index(&blob)
            .expect("read index before removing first chunk");
        let first = index.chunks.first().expect("first chunk");
        std::fs::remove_file(d6.store().cas().object_path(&first.id)).expect("remove first chunk");
    }
    if missing_index {
        std::fs::remove_file(d6.store().cas().chunk_index_path(&blob)).expect("remove chunk index");
    }
    (blob, corrupt_chunk)
}

fn chunk_repair_payload() -> Vec<u8> {
    let mut bytes = vec![0_u8; 5 * 1024 * 1024 + 123];
    let mut random = 0x5eed_c0de_f00d_beef_u64;
    for byte in &mut bytes {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        *byte = random.to_le_bytes()[0];
    }
    bytes
}

#[test]
fn judge_repairs_corrupt_chunked_blob_from_git() {
    let bytes = chunk_repair_payload();

    for (case, oversized, missing_index, missing_first) in [
        ("flipped", false, false, false),
        ("oversized", true, false, false),
        ("missing-index-flipped", false, true, false),
        ("missing-index-oversized", true, true, false),
        ("missing-first-corrupt-later", false, false, true),
    ] {
        let tag = format!("d6-judge-chunk-{case}-{}", fastrand_name());
        let (base, source, root, mirror, store) = world(&tag);
        let mirror_s = mirror.to_string_lossy().into_owned();
        let main_hex =
            crate::sources::test_git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"])
                .expect("main oid");
        let (worker_hex, tracking_ref) = fetch_large_blob_worker(&base, &source, &mirror, &bytes);
        let local = local_d6_for_project(&store, &root, &mirror_s);
        let d6 = local.d6_workspace();
        seed_mirror_project_main_ref(d6, &main_hex);

        super::Judge::sync_judge_main_into_d6(
            d6,
            &mirror,
            &main_hex,
            Some(&worker_hex),
            Some(&tracking_ref),
        )
        .expect("initial large-blob import");
        let worker_oid = spawn_cas::GitOid::parse_hex(&worker_hex).expect("worker oid");
        let row = d6
            .ledger()
            .get_snapshot_by_oid(&worker_oid)
            .expect("read worker row")
            .expect("worker row exists");
        let (blob, corrupt_chunk) =
            damage_worker_blob_for_repair(d6, &row, oversized, missing_index, missing_first);
        assert!(
            d6.store().cas().verify_stored_chunk_index(&blob).is_err(),
            "{case}: damaged chunk must fail verification"
        );
        let missing = d6
            .store()
            .missing_object(
                &row.id,
                &row.tree,
                &mut spawn_host::VerifiedCasObjects::default(),
            )
            .expect("inspect and repair damaged chunk");
        assert_eq!(missing.as_ref(), Some(&blob), "{case}: blob is repairable");
        if oversized {
            assert!(
                d6.store().cas().has(&corrupt_chunk),
                "{case}: verification must not unlink an oversized chunk by pathname; \
                 reimport repairs it by content identity"
            );
        }

        super::Judge::sync_judge_main_into_d6(
            d6,
            &mirror,
            &main_hex,
            Some(&worker_hex),
            Some(&tracking_ref),
        )
        .unwrap_or_else(|error| panic!("{case}: judge chunk repair failed: {error}"));
        assert_eq!(
            d6.store()
                .cas()
                .read_blob(&blob)
                .expect("intact repaired blob"),
            bytes,
            "{case}: repaired bytes must match the Git file"
        );
        assert!(
            d6.store().cas().has(&corrupt_chunk),
            "{case}: first reimport must install the expected chunk inode"
        );
        d6.store()
            .cas()
            .verify_stored_chunk_index(&blob)
            .unwrap_or_else(|error| panic!("{case}: repaired index must verify: {error}"));
        super::Judge::sync_judge_main_into_d6(
            d6,
            &mirror,
            &main_hex,
            Some(&worker_hex),
            Some(&tracking_ref),
        )
        .expect("retry after chunk repair");
        assert_d6_snapshot_complete(d6, &worker_hex);

        let _ = std::fs::remove_dir_all(&base);
    }
}

fn native_tag_only_project_mirror(
    base: &std::path::Path,
    store: &TestD6Store,
    pair: &NativeJudgePair,
) -> std::path::PathBuf {
    use crate::sources::test_git as git;

    let mirror = base.join(format!("independent-project-b-{}", fastrand_name()));
    let tracking_ref = format!("refs/spawn-integrate/r8_cross_project_{}", fastrand_name());
    spawn_host::GitBorderAdapter::new()
        .export_refs(
            store.store(),
            Some(store.ledger().as_ref()),
            &mirror,
            &[spawn_host::BorderRefTarget {
                git_ref: tracking_ref.clone(),
                snapshot: pair.worker_snapshot.clone(),
            }],
        )
        .expect("export native A/B into independent project B");
    let mirror_s = mirror.to_string_lossy().into_owned();
    let worker_hex = pair.worker_git_oid.to_hex();
    git(&["--git-dir", &mirror_s, "tag", "native-root", &worker_hex])
        .expect("tag worker B in independent mirror");
    git(&["--git-dir", &mirror_s, "update-ref", "-d", &tracking_ref])
        .expect("leave only the native tag as B's Git root");
    mirror
}

fn native_tag_only_mirror_for_commit(
    base: &std::path::Path,
    store: &TestD6Store,
    snapshot: &spawn_cas::Digest,
    git_oid: &spawn_cas::GitOid,
) -> std::path::PathBuf {
    use crate::sources::test_git as git;

    let mirror = base.join(format!("independent-project-a-{}", fastrand_name()));
    let tracking_ref = format!("refs/spawn-integrate/r10_cross_project_{}", fastrand_name());
    spawn_host::GitBorderAdapter::new()
        .export_refs(
            store.store(),
            Some(store.ledger().as_ref()),
            &mirror,
            &[spawn_host::BorderRefTarget {
                git_ref: tracking_ref.clone(),
                snapshot: snapshot.clone(),
            }],
        )
        .expect("export native A into independent mirror");
    let mirror_s = mirror.to_string_lossy().into_owned();
    let ancestor_hex = git_oid.to_hex();
    git(&["--git-dir", &mirror_s, "tag", "native-root", &ancestor_hex]).expect("tag native A");
    git(&["--git-dir", &mirror_s, "update-ref", "-d", &tracking_ref])
        .expect("leave only A's native tag as the Git root");
    mirror
}

fn record_project_b_tracker(
    store: &TestD6Store,
    main_row: &spawn_host::LedgerSnapshot,
    project_b: &str,
) -> spawn_cas::Digest {
    use spawn_host::RefLedger as _;

    let tree = native_test_tree_with_file(
        store.store(),
        &main_row.tree,
        b"project-b-tracked.txt",
        b"project B is visible in list_projects\n",
    );
    let (snapshot, git_oid) = put_native_test_commit(
        store.store(),
        tree.clone(),
        vec![main_row.id.clone()],
        &[main_row.git_oid],
        "project B tracker",
        1_700_000_300_000,
    );
    store
        .ledger()
        .record_snapshot(
            &snapshot,
            &git_oid,
            &tree,
            std::slice::from_ref(&main_row.id),
            project_b,
            1_700_000_300_000,
        )
        .expect("record a snapshot owned by B");
    snapshot
}

#[test]
fn judge_untracked_mirror_tags_do_not_authorize_or_gc_root_native_ancestors() {
    use spawn_host::RefLedger as _;

    let tag = format!("d6-judge-untracked-b-{}", fastrand_name());
    let (base, _source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_row = store
        .main_snapshot()
        .expect("read main row")
        .expect("main snapshot exists");
    let pair = seed_native_judge_pair(&store, &main_row, &mirror_s);
    let project_b = native_tag_only_project_mirror(&base, &store, &pair);
    let project_b_s = project_b.to_string_lossy().into_owned();
    let local_b = local_d6_for_project(&store, &root, &project_b_s);
    let d6_b = local_b.d6_workspace();

    assert!(
        !d6_b
            .ledger()
            .list_projects()
            .expect("list tracked projects")
            .iter()
            .any(|project| project == &project_b_s),
        "B must start entirely untracked: no D6 refs or owned snapshot rows"
    );
    let ancestor_hex = pair.ancestor_git_oid.to_hex();
    assert_eq!(
        d6_b.try_resolve_authorized_snapshot(&ancestor_hex)
            .expect("authorization check through untracked B"),
        None,
        "B's tag must not authorize another project's A while B is untracked"
    );

    run_test_persistent_gc(d6_b);
    for (label, id) in [("A", &pair.ancestor_snapshot), ("B", &pair.worker_snapshot)] {
        assert!(
            !d6_b.store().cas().has(id),
            "untracked B's tag must not root native {label} under persistent GC"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn judge_tracked_mirror_tags_authorize_and_gc_root_after_a_ref_disappears() {
    use spawn_host::RefLedger as _;

    for tracked_by_ref in [false, true] {
        let label = if tracked_by_ref { "ref" } else { "snapshot" };
        let tag = format!("d6-judge-tracked-b-{label}-{}", fastrand_name());
        let (base, _source, root, mirror, store) = world(&tag);
        let mirror_s = mirror.to_string_lossy().into_owned();
        let main_row = store
            .main_snapshot()
            .expect("read main row")
            .expect("main snapshot exists");
        let pair = seed_native_judge_pair(&store, &main_row, &mirror_s);
        let project_b = native_tag_only_project_mirror(&base, &store, &pair);
        let project_b_s = project_b.to_string_lossy().into_owned();
        let tracker = record_project_b_tracker(&store, &main_row, &project_b_s);

        store
            .ledger()
            .cas_ref(
                "other-project",
                "refs/heads/native-a",
                spawn_host::D6RefKind::Branch,
                None,
                &pair.ancestor_snapshot,
                "give A a temporary own ref",
            )
            .expect("seed A's own ref");
        if tracked_by_ref {
            store
                .ledger()
                .land_main_ref(
                    &project_b_s,
                    "main",
                    None,
                    &tracker,
                    None,
                    "track B by a D6 main ref",
                )
                .expect("seed B's D6 main ref");
        }

        let local_b = local_d6_for_project(&store, &root, &project_b_s);
        let d6_b = local_b.d6_workspace();
        let retired = store
            .ledger()
            .0
            .retire_project_refs("other-project", "R8: remove A's own ref")
            .expect("retire A's ref");
        assert_eq!(retired, 1, "A's temporary ref must disappear");
        assert!(
            d6_b.ledger()
                .list_refs(Some("other-project"))
                .expect("list A refs")
                .is_empty(),
            "A must have no own D6 ref before B's tag is the only root"
        );
        assert!(
            d6_b.ledger()
                .list_projects()
                .expect("list tracked projects")
                .iter()
                .any(|project| project == &project_b_s),
            "B must be tracked by {label}"
        );

        let ancestor_hex = pair.ancestor_git_oid.to_hex();
        assert!(
            d6_b.try_resolve_authorized_snapshot(&ancestor_hex)
                .expect("authorization through tracked B")
                .is_some(),
            "tracked B ({label}) must authorize cross-project A through its native tag"
        );
        run_test_persistent_gc(d6_b);
        let resolved_a = d6_b
            .try_resolve_snapshot(&ancestor_hex)
            .expect("read preserved native A envelope after GC");
        assert!(
            resolved_a.is_some(),
            "tracked B ({label}) must preserve native v2 A after A's own ref disappears"
        );
        assert!(
            d6_b.store().cas().has(&pair.worker_snapshot),
            "tracked B ({label}) must preserve native v2 B through its tag"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}

fn assert_recorded_snapshot_complete<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    snapshot: &spawn_cas::Digest,
    tree: &spawn_cas::Digest,
) {
    let missing = d6
        .store()
        .missing_object(
            snapshot,
            tree,
            &mut spawn_host::VerifiedCasObjects::default(),
        )
        .expect("inspect recorded snapshot content");
    assert_eq!(missing, None, "snapshot {snapshot} is missing {missing:?}");
}

fn assert_native_v2_commit<L: spawn_host::RefLedger>(
    d6: &spawn_host::D6Workspace<L>,
    snapshot: &spawn_cas::Digest,
) {
    assert!(matches!(
        d6.store().cas().get_commit_object(snapshot),
        Ok(spawn_cas::CommitObject::V2(_))
    ));
}

fn make_sparse_oversized_file(path: &std::path::Path, len: u64) {
    use std::os::unix::fs::PermissionsExt as _;

    let mut permissions = std::fs::metadata(path)
        .expect("oversized target metadata")
        .permissions();
    permissions.set_mode(0o644);
    std::fs::set_permissions(path, permissions.clone()).expect("make target writable");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open target for sparse growth");
    file.set_len(len).expect("grow target without allocating");
    drop(file);
    permissions.set_mode(0o444);
    std::fs::set_permissions(path, permissions).expect("restore read-only mode");
    assert_eq!(
        std::fs::metadata(path)
            .expect("sparse target metadata")
            .len(),
        len
    );
}

#[test]
fn judge_repairs_sparse_oversized_commit_and_tree_from_git() {
    let tag = format!("d6-judge-sparse-metadata-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_hex =
        crate::sources::test_git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"])
            .expect("main oid");
    let (worker_hex, tracking_ref) =
        fetch_remote_worker_into_private_tracking(&base, &source, &mirror, "agent_sparse_meta_r9");
    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    seed_mirror_project_main_ref(d6, &main_hex);
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("initial metadata import");
    let worker_oid = spawn_cas::GitOid::parse_hex(&worker_hex).expect("worker oid");
    let row = d6
        .ledger()
        .get_snapshot_by_oid(&worker_oid)
        .expect("read worker row")
        .expect("worker row exists");

    let oversized = 256_u64 * 1024 * 1024;
    let commit_path = d6.store().cas().object_path(&row.id);
    let tree_path = d6.store().cas().object_path(&row.tree);
    make_sparse_oversized_file(&commit_path, oversized);
    make_sparse_oversized_file(&tree_path, oversized);
    let commit_error = d6
        .store()
        .cas()
        .get_commit_object(&row.id)
        .expect_err("oversized commit must not be read into memory");
    assert!(
        matches!(commit_error, spawn_cas::CasError::TooLarge { .. }),
        "commit read must be bounded, got {commit_error:?}"
    );
    let tree_error = d6
        .store()
        .cas()
        .read_tree(&row.tree)
        .expect_err("oversized tree must not be read into memory");
    assert!(
        matches!(tree_error, spawn_cas::CasError::TooLarge { .. }),
        "tree read must be bounded, got {tree_error:?}"
    );
    assert!(commit_path.exists() && tree_path.exists());

    let missing = d6
        .store()
        .missing_object(
            &row.id,
            &row.tree,
            &mut spawn_host::VerifiedCasObjects::default(),
        )
        .expect("oversized metadata is repairable");
    assert_eq!(missing.as_ref(), Some(&row.id));
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("first Judge retry repairs commit and tree from Git");
    assert_d6_snapshot_complete(d6, &worker_hex);
    for path in [&commit_path, &tree_path] {
        let repaired_len = std::fs::metadata(path).expect("repaired metadata").len();
        assert!(
            repaired_len <= spawn_cas::CHUNK_MAX as u64,
            "repair must replace the sparse giant inode ({repaired_len} bytes)"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn judge_repairs_oversized_chunk_index_from_git_first_retry() {
    let bytes = chunk_repair_payload();
    let tag = format!("d6-judge-sparse-index-{}", fastrand_name());
    let (base, source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_hex =
        crate::sources::test_git(&["--git-dir", &mirror_s, "rev-parse", "refs/heads/main"])
            .expect("main oid");
    let (worker_hex, tracking_ref) = fetch_large_blob_worker(&base, &source, &mirror, &bytes);
    let local = local_d6_for_project(&store, &root, &mirror_s);
    let d6 = local.d6_workspace();
    seed_mirror_project_main_ref(d6, &main_hex);
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("initial chunked import");
    let worker_oid = spawn_cas::GitOid::parse_hex(&worker_hex).expect("worker oid");
    let row = d6
        .ledger()
        .get_snapshot_by_oid(&worker_oid)
        .expect("read worker row")
        .expect("worker row exists");
    let leaves = d6.store().flatten_tree(&row.tree).expect("flatten worker");
    let blob = leaves
        .get(b"big.bin".as_slice())
        .and_then(spawn_cas::TreeEntry::digest)
        .expect("large worker blob")
        .clone();
    let index_path = d6.store().cas().chunk_index_path(&blob);
    make_sparse_oversized_file(
        &index_path,
        u64::try_from(spawn_cas::CHUNK_MAX + 1).expect("index bound"),
    );

    let index_error = d6
        .store()
        .cas()
        .read_chunk_index(&blob)
        .expect_err("oversized index must not be read into memory");
    assert!(
        matches!(index_error, spawn_cas::CasError::TooLarge { .. }),
        "index read must be bounded, got {index_error:?}"
    );
    let missing = d6
        .store()
        .missing_object(
            &row.id,
            &row.tree,
            &mut spawn_host::VerifiedCasObjects::default(),
        )
        .expect("oversized chunk index is repairable");
    assert_eq!(missing.as_ref(), Some(&blob));
    super::Judge::sync_judge_main_into_d6(
        d6,
        &mirror,
        &main_hex,
        Some(&worker_hex),
        Some(&tracking_ref),
    )
    .expect("first Judge retry repairs the oversized chunk index");
    d6.store()
        .cas()
        .verify_stored_chunk_index(&blob)
        .expect("repaired index and chunks verify");
    assert_eq!(
        d6.store().cas().read_blob(&blob).expect("repaired blob"),
        bytes
    );
    assert_d6_snapshot_complete(d6, &worker_hex);

    let _ = std::fs::remove_dir_all(&base);
}

fn add_ordinary_git_tip_above_native_b(
    store: &TestD6Store,
    project_b: &std::path::Path,
    pair: &NativeJudgePair,
) -> (String, spawn_host::LedgerSnapshot) {
    use spawn_host::RefLedger as _;

    let project_b_s = project_b.to_string_lossy().into_owned();
    let worker_hex = pair.worker_git_oid.to_hex();
    let worker_tree = crate::sources::test_git(&[
        "--git-dir",
        &project_b_s,
        "rev-parse",
        &format!("{worker_hex}^{{tree}}"),
    ])
    .expect("read B tree");
    let tip_hex = crate::sources::test_git(&[
        "--git-dir",
        &project_b_s,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
        "commit-tree",
        &worker_tree,
        "-p",
        &worker_hex,
        "-m",
        "ordinary Git tip C",
    ])
    .expect("create C");
    crate::sources::test_git(&[
        "--git-dir",
        &project_b_s,
        "tag",
        "-f",
        "native-root",
        &tip_hex,
    ])
    .expect("move the only mirror tag to C");
    let tip_git_oid = spawn_cas::GitOid::parse_hex(&tip_hex).expect("C oid");
    spawn_host::GitBorderAdapter::new()
        .import_bare_commit(
            store.store(),
            store.ledger().as_ref(),
            &project_b_s,
            project_b,
            tip_git_oid,
            "refs/tags/native-root",
        )
        .expect("record C above native B");
    let tip_row = store
        .ledger()
        .get_snapshot_by_oid(&tip_git_oid)
        .expect("read C row")
        .expect("C row exists");
    (tip_hex, tip_row)
}

fn add_ordinary_git_commit_on_tree(
    store: &TestD6Store,
    project: &std::path::Path,
    tree_hex: &str,
    parent_hex: &str,
    message: &str,
) -> (String, spawn_host::LedgerSnapshot) {
    use spawn_host::RefLedger as _;

    let project_s = project.to_string_lossy().into_owned();
    let commit_hex = crate::sources::test_git(&[
        "--git-dir",
        &project_s,
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
        "commit-tree",
        tree_hex,
        "-p",
        parent_hex,
        "-m",
        message,
    ])
    .expect("create ordinary Git commit");
    crate::sources::test_git(&[
        "--git-dir",
        &project_s,
        "tag",
        "-f",
        "native-root",
        &commit_hex,
    ])
    .expect("move the only mirror tag to the new commit");
    let commit_git_oid = spawn_cas::GitOid::parse_hex(&commit_hex).expect("new commit oid");
    spawn_host::GitBorderAdapter::new()
        .import_bare_commit(
            store.store(),
            store.ledger().as_ref(),
            &project_s,
            project,
            commit_git_oid,
            "refs/tags/native-root",
        )
        .expect("record ordinary Git commit");
    let row = store
        .ledger()
        .get_snapshot_by_oid(&commit_git_oid)
        .expect("read ordinary commit row")
        .expect("ordinary commit row exists");
    (commit_hex, row)
}

#[test]
fn persistent_gc_missing_mirror_tip_preserves_native_ancestor_for_judge_retry() {
    use spawn_host::RefLedger as _;

    let tag = format!("d6-judge-missing-tip-gc-{}", fastrand_name());
    let (base, _source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_row = store
        .main_snapshot()
        .expect("main row")
        .expect("main exists");
    let pair = seed_native_judge_pair(&store, &main_row, &mirror_s);
    let project_b = native_tag_only_project_mirror(&base, &store, &pair);
    let project_b_s = project_b.to_string_lossy().into_owned();

    // C is an ordinary Git-built child of native B. Unlike an irrecoverable
    // native v2 tip, C can be reimported from Git after GC; B and A are the
    // canonical native ancestors the fallback must preserve.
    let (tip_hex, tip_row) = add_ordinary_git_tip_above_native_b(&store, &project_b, &pair);

    store
        .ledger()
        .cas_ref(
            "other-project",
            "refs/heads/native-a",
            spawn_host::D6RefKind::Branch,
            None,
            &pair.ancestor_snapshot,
            "temporary A ref",
        )
        .expect("seed A ref");
    store
        .ledger()
        .0
        .retire_project_refs("other-project", "remove A's temporary ref")
        .expect("retire A ref");

    let local_b = local_d6_for_project(&store, &root, &project_b_s);
    let d6_b = local_b.d6_workspace();
    let ancestor_row = d6_b
        .ledger()
        .get_snapshot(&pair.ancestor_snapshot)
        .expect("read A row")
        .expect("A row exists");
    let ancestor_leaves = d6_b
        .store()
        .flatten_tree(&ancestor_row.tree)
        .expect("flatten A tree before GC");
    assert!(!ancestor_leaves.is_empty());
    assert_recorded_snapshot_complete(d6_b, &pair.ancestor_snapshot, &ancestor_row.tree);

    assert!(
        d6_b.store()
            .cas()
            .remove_object(&tip_row.id)
            .expect("remove C envelope"),
        "C envelope must exist before removal"
    );
    run_test_persistent_gc(d6_b);

    assert!(
        d6_b.store().cas().has(&pair.worker_snapshot),
        "missing C mirror tip must preserve its immediate native B parent"
    );
    assert!(
        d6_b.store().cas().has(&pair.ancestor_snapshot),
        "missing C mirror tip must not make A eligible for GC"
    );
    assert!(
        matches!(
            d6_b.store()
                .cas()
                .get_commit_object(&pair.ancestor_snapshot),
            Ok(spawn_cas::CommitObject::V2(_))
        ),
        "canonical native v2 A envelope must survive"
    );
    assert!(d6_b.store().cas().has(&ancestor_row.tree));
    for leaf in ancestor_leaves.values() {
        if let Some(digest) = leaf.digest() {
            assert!(
                d6_b.store().cas().has(&digest),
                "A blob {digest} must survive GC"
            );
        }
    }
    assert_recorded_snapshot_complete(d6_b, &pair.ancestor_snapshot, &ancestor_row.tree);

    let main_hex = main_row.git_oid.to_hex();
    super::Judge::sync_judge_main_into_d6(d6_b, &project_b, &main_hex, Some(&tip_hex), None)
        .expect("Judge reimports missing C through its live native tag");
    assert_d6_snapshot_complete(d6_b, &tip_hex);
    assert!(d6_b.store().cas().has(&pair.ancestor_snapshot));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn persistent_gc_missing_intermediate_preserves_native_ancestor_for_judge_retry() {
    use spawn_host::RefLedger as _;

    let tag = format!("d6-judge-missing-middle-gc-{}", fastrand_name());
    let (base, _source, root, mirror, store) = world(&tag);
    let mirror_s = mirror.to_string_lossy().into_owned();
    let main_row = store
        .main_snapshot()
        .expect("main row")
        .expect("main exists");
    let (ancestor_snapshot, ancestor_git_oid, _) = seed_native_judge_ancestor_a(&store, &main_row);
    let project_b =
        native_tag_only_mirror_for_commit(&base, &store, &ancestor_snapshot, &ancestor_git_oid);
    let project_b_s = project_b.to_string_lossy().into_owned();
    let main_tree_hex = crate::sources::test_git(&[
        "--git-dir",
        &mirror_s,
        "rev-parse",
        "refs/heads/main^{tree}",
    ])
    .expect("read main tree");
    let ancestor_hex = ancestor_git_oid.to_hex();
    let (b_hex, b_row) = add_ordinary_git_commit_on_tree(
        &store,
        &project_b,
        &main_tree_hex,
        &ancestor_hex,
        "ordinary reimportable B",
    );
    let (c_hex, c_row) = add_ordinary_git_commit_on_tree(
        &store,
        &project_b,
        &main_tree_hex,
        &b_hex,
        "ordinary live C",
    );
    assert_eq!(b_row.parents, vec![ancestor_snapshot.clone()]);
    assert_eq!(c_row.parents, vec![b_row.id.clone()]);

    let local_b = local_d6_for_project(&store, &root, &project_b_s);
    let d6_b = local_b.d6_workspace();
    let ancestor_row = d6_b
        .ledger()
        .get_snapshot(&ancestor_snapshot)
        .expect("read A row")
        .expect("A row exists");
    let ancestor_leaves = d6_b
        .store()
        .flatten_tree(&ancestor_row.tree)
        .expect("flatten A tree before GC");
    let ancestor_only_blob = ancestor_leaves
        .get(b"native-ancestor.txt".as_slice())
        .and_then(spawn_cas::TreeEntry::digest)
        .expect("A-specific blob")
        .clone();
    let c_leaves = d6_b
        .store()
        .flatten_tree(&c_row.tree)
        .expect("flatten C tree");
    assert!(
        !c_leaves.contains_key(b"native-ancestor.txt".as_slice()),
        "A-specific blob must be unshared with live C"
    );

    assert!(
        d6_b.store()
            .cas()
            .remove_object(&b_row.id)
            .expect("remove B"),
        "only B's envelope is removed"
    );
    run_test_persistent_gc(d6_b);

    assert!(d6_b.store().cas().has(&c_row.id), "C must remain a root");
    assert!(!d6_b.store().cas().has(&b_row.id));
    assert_native_v2_commit(d6_b, &ancestor_snapshot);
    assert!(d6_b.store().cas().has(&ancestor_row.tree));
    assert!(
        d6_b.store().cas().has(&ancestor_only_blob),
        "A-only blob must survive GC"
    );
    for leaf in ancestor_leaves.values() {
        if let Some(digest) = leaf.digest() {
            assert!(
                d6_b.store().cas().has(&digest),
                "A blob {digest} must survive GC"
            );
        }
    }
    assert_recorded_snapshot_complete(d6_b, &ancestor_snapshot, &ancestor_row.tree);

    let main_hex = main_row.git_oid.to_hex();
    super::Judge::sync_judge_main_into_d6(d6_b, &project_b, &main_hex, Some(&c_hex), None)
        .expect("Judge reimports missing ordinary B while preserving native A");
    assert_d6_snapshot_complete(d6_b, &c_hex);
    assert_recorded_snapshot_complete(d6_b, &b_row.id, &b_row.tree);
    assert_recorded_snapshot_complete(d6_b, &ancestor_snapshot, &ancestor_row.tree);
    assert_native_v2_commit(d6_b, &ancestor_snapshot);

    let _ = std::fs::remove_dir_all(&base);
}

fn hygiene_test_contract(
    lease_dir: &str,
    invariants: std::collections::BTreeSet<spawn_core::coord::Invariant>,
) -> spawn_core::coord::TaskContract {
    use spawn_core::coord::{
        Acceptance, BaseRef, ContextRef, FileLockLease, LeaseMode, LeasePath, NonEmpty, RepoPath,
        Sha256, TaskContract, Text,
    };
    use spawn_core::id::CommitId;

    TaskContract {
        task: 42,
        revision: 1,
        mission: 7,
        source: Text::new("origin/main").expect("valid source"),
        base: BaseRef {
            commit: CommitId::new("1111111111111111111111111111111111111111")
                .expect("valid commit"),
            snapshot: Sha256::of(b"base"),
        },
        goal: Text::new("test pre-gate contract hygiene").expect("valid goal"),
        non_goals: Vec::new(),
        leases: [FileLockLease {
            path: LeasePath::Dir(RepoPath::new(lease_dir).expect("valid lease path")),
            mode: LeaseMode::Exclusive,
        }]
        .into_iter()
        .collect(),
        invariants,
        acceptance: NonEmpty::new(vec![Acceptance::Review {}]).expect("non-empty acceptance"),
        context: ContextRef {
            bundle: Sha256::of(b"ctx"),
            through_event: 1,
        },
        split_from: None,
    }
}

#[test]
fn pre_gate_contract_hygiene_passes_clean_in_lease_changes() {
    use spawn_core::coord::{
        Invariant, MerkleFileChange, ProductionSource, ProtectedList, RepoPath, Sha256,
    };

    let protected_bytes = b"docs/protected.md\nscripts/\n";
    let list_digest = Sha256::of(protected_bytes);
    let protected_list = ProtectedList::parse(protected_bytes).expect("valid protected list");
    let mut protected_lists = std::collections::BTreeMap::new();
    protected_lists.insert(list_digest, protected_list);

    let invariants = [
        Invariant::LeasesRespected {},
        Invariant::ProtectedPathsUntouched { list: list_digest },
        Invariant::NoBuildTimeCode {},
    ]
    .into_iter()
    .collect();
    let contract = hygiene_test_contract("src", invariants);
    let path = RepoPath::new("src/clean.rs").expect("valid path");
    let source = "pub fn answer() -> i32 { 42 }\n".to_string();
    let blob = Sha256::of(source.as_bytes());
    let changes = vec![MerkleFileChange::Added {
        path: path.clone(),
        result_blob: blob,
    }];
    let prod_sources = vec![ProductionSource {
        path,
        content: source,
    }];

    let violations = super::evaluate_pre_gate_contract_hygiene(
        &contract,
        &changes,
        &protected_lists,
        &prod_sources,
    );
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn pre_gate_contract_hygiene_rejects_out_of_lease_protected_and_adr013() {
    use spawn_core::coord::{
        Invariant, MerkleFileChange, ProductionSource, ProtectedList, RepoPath, Sha256,
    };

    let protected_bytes = b"scripts/\n";
    let list_digest = Sha256::of(protected_bytes);
    let protected_list = ProtectedList::parse(protected_bytes).expect("valid protected list");
    let mut protected_lists = std::collections::BTreeMap::new();
    protected_lists.insert(list_digest, protected_list);

    let invariants = [
        Invariant::LeasesRespected {},
        Invariant::ProtectedPathsUntouched { list: list_digest },
        Invariant::NoBuildTimeCode {},
    ]
    .into_iter()
    .collect();
    let contract = hygiene_test_contract("src", invariants);

    let outside_path = RepoPath::new("crates/other.rs").expect("valid path");
    let protected_path = RepoPath::new("scripts/gate.sh").expect("valid path");
    let tainted_path = RepoPath::new("src/bad.rs").expect("valid path");
    let tainted_src =
        "pub fn bad() -> Option<String> { std::env::var(\"SPAWN_TEST_MODE\").ok() }\n".to_string();

    let changes = vec![
        MerkleFileChange::Added {
            path: outside_path,
            result_blob: Sha256::of(b"other"),
        },
        MerkleFileChange::Modified {
            path: protected_path,
            base_blob: Sha256::of(b"old"),
            result_blob: Sha256::of(b"new"),
        },
        MerkleFileChange::Added {
            path: tainted_path.clone(),
            result_blob: Sha256::of(tainted_src.as_bytes()),
        },
    ];
    let prod_sources = vec![ProductionSource {
        path: tainted_path,
        content: tainted_src,
    }];

    let violations = super::evaluate_pre_gate_contract_hygiene(
        &contract,
        &changes,
        &protected_lists,
        &prod_sources,
    );
    let kinds: Vec<&str> = violations.iter().map(|v| v.invariant).collect();
    assert!(kinds.contains(&"leases_respected"), "{violations:?}");
    assert!(
        kinds.contains(&"protected_paths_untouched"),
        "{violations:?}"
    );
    assert!(kinds.contains(&"no_build_time_code"), "{violations:?}");

    let missing_protected = super::evaluate_pre_gate_contract_hygiene(
        &contract,
        &[],
        &std::collections::BTreeMap::new(),
        &[],
    );
    assert!(
        missing_protected
            .iter()
            .any(|v| v.invariant == "protected_paths_untouched" && v.path.is_none()),
        "{missing_protected:?}"
    );
}

#[test]
fn verify_gate_acceptance_evidence_enforces_checks_scenarios_tests_and_quarantine() {
    use spawn_core::coord::{Acceptance, NonEmpty};

    let text = |s: &str| spawn_core::coord::Text::new(s).expect("text");
    let acceptance = NonEmpty::new(vec![
        Acceptance::Check {
            name: text("tests"),
        },
        Acceptance::Scenario { name: text("040") },
        Acceptance::Test {
            name: text("coord::tests::chain"),
        },
    ])
    .expect("acc");
    let good = json!({
        "verdict": "accepted",
        "passed": ["check-tests.sh", "040.sh"],
        "verified_tests": ["coord::tests::chain::valid_leaf"],
        "inputs": { "scenarios_sha256": "a".repeat(64) },
        "env": { "gate_script_sha256": "b".repeat(64) },
    });
    super::verify_gate_acceptance_evidence(&acceptance, &good).expect("valid verdict passes");
    let d1 = super::resolve_gate_verifier_digest(&good["inputs"], &good["env"])
        .expect("verifier digest");
    let d2 = super::resolve_gate_verifier_digest(
        &good["inputs"],
        &json!({ "gate_script_sha256": "c".repeat(64) }),
    )
    .expect("updated gate script digest");
    assert_ne!(d1, d2, "gate.sh change must alter verifier_digest");

    let reused_only = json!({
        "verdict": "accepted",
        "passed": ["check-tests.sh"],
        "reused": ["040.sh"],
        "verified_tests": ["coord::tests::chain::valid_leaf"],
    });
    assert!(
        super::verify_gate_acceptance_evidence(&acceptance, &reused_only).is_err(),
        "reused scenario from base cache must not satisfy Scenario acceptance"
    );

    let quarantined = json!({
        "verdict": "accepted",
        "passed": ["check-tests.sh", "040.sh"],
        "quarantined": ["040.sh"],
        "verified_tests": ["coord::tests::chain::valid_leaf"],
    });
    assert!(super::verify_gate_acceptance_evidence(&acceptance, &quarantined).is_err());

    let unverified_test = json!({
        "verdict": "accepted",
        "passed": ["check-tests.sh", "040.sh"],
    });
    assert!(super::verify_gate_acceptance_evidence(&acceptance, &unverified_test).is_err());

    let probe_verdict = json!({
        "verdict": "accepted",
        "probe": true,
        "passed": ["check-tests.sh", "040.sh"],
        "verified_tests": ["coord::tests::chain::valid_leaf"],
    });
    assert!(super::verify_gate_acceptance_evidence(&acceptance, &probe_verdict).is_err());

    let rev = NonEmpty::new(vec![Acceptance::Review {}]).expect("rev");
    assert!(super::verify_gate_acceptance_evidence(&rev, &good).is_err());
    super::verify_gate_acceptance_evidence_with_review(&rev, &good, true)
        .expect("signed handoff review unblocks mixed/review gate acceptance");
    assert!(super::resolve_gate_verifier_digest(&json!({"base": "abc"}), &good["env"]).is_err());
    assert!(super::resolve_gate_verifier_digest(&good["inputs"], &json!({})).is_err());
}

#[test]
fn pre_gate_hygiene_blocks_mode_changed_out_of_scope_and_protected() {
    use spawn_core::coord::{
        FileMode, Invariant, MerkleFileChange, ProtectedList, RepoPath, Sha256,
    };

    let prot_bytes = b"scripts/\n";
    let list_digest = Sha256::of(prot_bytes);
    let protected_lists = std::collections::BTreeMap::from([(
        list_digest,
        ProtectedList::parse(prot_bytes).expect("protected"),
    )]);
    let contract = hygiene_test_contract(
        "src",
        [
            Invariant::LeasesRespected {},
            Invariant::ProtectedPathsUntouched { list: list_digest },
        ]
        .into_iter()
        .collect(),
    );
    let ch = vec![MerkleFileChange::ModeChanged {
        path: RepoPath::new("scripts/gate.sh").expect("path"),
        blob: Sha256::of(b"#!/bin/sh\necho ok\n"),
        base_mode: FileMode::Regular,
        result_mode: FileMode::Executable,
    }];
    let violations =
        super::evaluate_pre_gate_contract_hygiene(&contract, &ch, &protected_lists, &[]);
    let kinds: Vec<&str> = violations.iter().map(|v| v.invariant).collect();
    assert!(kinds.contains(&"leases_respected"), "{violations:?}");
    assert!(
        kinds.contains(&"protected_paths_untouched"),
        "{violations:?}"
    );
}

#[test]
fn candidate_d6_tree_impact_uses_snapshot_manifests_not_host_root() {
    use spawn_cas::{Tree, TreeEntry, TreeEntryKind};

    let dir = std::env::temp_dir().join(format!("spawn-d6-impact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cas = spawn_host::CasMerkleStore::open(dir.join("cas")).expect("open cas");
    let put_blob = |text: &str| cas.put_bytes_blob(text.as_bytes()).expect("blob");
    let put_dir = |entries: Vec<TreeEntry>| {
        cas.put_tree_cached(&Tree::from_entries(entries).expect("tree"))
            .expect("put tree")
    };
    let (rb, rl) =
        put_blob("[workspace]\nmembers = [\"crates/c1\", \"crates/c2\", \"crates/c3\"]\n");
    let (c1b, c1l) = put_blob("[package]\nname = \"c1\"\nversion = \"0.1.0\"\n");
    let (c2b, c2l) =
        put_blob("[package]\nname = \"c2\"\nversion = \"0.1.0\"\n[dependencies]\nc1 = \"*\"\n");
    let (c3b, c3l) = put_blob("[package]\nname = \"c3\"\nversion = \"0.1.0\"\n");
    let d1 = put_dir(vec![TreeEntry::file(b"Cargo.toml", &c1b, c1l)]);
    let d2 = put_dir(vec![TreeEntry::file(b"Cargo.toml", &c2b, c2l)]);
    let d3 = put_dir(vec![TreeEntry::file(b"Cargo.toml", &c3b, c3l)]);
    let crates_dir = put_dir(vec![
        TreeEntry::dir(b"c1", &d1),
        TreeEntry::dir(b"c2", &d2),
        TreeEntry::dir(b"c3", &d3),
    ]);
    let root_tree = put_dir(vec![
        TreeEntry {
            kind: TreeEntryKind::File,
            name: b"Cargo.toml".to_vec(),
            id: rb.as_bytes(),
            size: rl,
        },
        TreeEntry::dir(b"crates", &crates_dir),
    ]);
    let touched = [spawn_core::coord::RepoPath::new("crates/c1/src/lib.rs").expect("p")];
    let impacted = super::compute_d6_workspace_impact(&cas, &root_tree.to_string(), &touched);
    assert_eq!(impacted, ["c1", "c2"]);
    let _ = std::fs::remove_dir_all(&dir);
}

// ── N252 self-heal batch: RC3 abort backoff / halt classification ──────────

#[test]
fn rc3_abort_backoff_sequence_defaults_and_parses_overrides() {
    // The production sequence spaces three infra aborts across >= 75 s so
    // they cannot weld the mission halt inside 63 s.
    assert_eq!(super::abort_backoff_sequence(None), vec![15, 60, 180]);
    assert_eq!(super::abort_backoff_sequence(Some("")), vec![15, 60, 180]);
    assert_eq!(
        super::abort_backoff_sequence(Some(" 1, 2, 3 ")),
        vec![1, 2, 3]
    );
    // A single value applies to every streak; zeros are allowed for fast tests.
    assert_eq!(super::abort_backoff_sequence(Some("0")), vec![0]);
    // Malformed entries fall back to the controlled default, never panic.
    assert_eq!(
        super::abort_backoff_sequence(Some("1, x, 3")),
        vec![15, 60, 180]
    );
    assert_eq!(
        super::abort_backoff_sequence(Some("1,,3")),
        vec![15, 60, 180]
    );
}

#[test]
fn rc3_abort_backoff_ms_walks_the_sequence_and_caps_at_the_last() {
    assert_eq!(super::abort_backoff_ms(1, None), 15_000);
    assert_eq!(super::abort_backoff_ms(2, None), 60_000);
    assert_eq!(super::abort_backoff_ms(3, None), 180_000);
    // Streaks past the sequence keep the longest wait (the anti-flap cap).
    assert_eq!(super::abort_backoff_ms(4, None), 180_000);
    assert_eq!(super::abort_backoff_ms(99, None), 180_000);
    // Test override: 0,0,0 makes the three-hit window instant in QA.
    assert_eq!(super::abort_backoff_ms(1, Some("0,0,0")), 0);
    assert_eq!(super::abort_backoff_ms(3, Some("0,0,0")), 0);
    assert_eq!(super::abort_backoff_ms(2, Some("30")), 30_000);
}

#[test]
fn rc3_abort_halt_streak_recognizes_only_the_three_abort_halt_reason() {
    assert_eq!(super::abort_halt_streak("3 gate aborts in a row"), Some(3));
    assert_eq!(super::abort_halt_streak("4 gate aborts in a row"), Some(4));
    // Below HALT_AFTER (3) the reason is not the halt rule's wording.
    assert_eq!(super::abort_halt_streak("2 gate aborts in a row"), None);
    // Manual pauses, code rejections and other halts are never auto-resumed.
    assert_eq!(super::abort_halt_streak("paused by owner"), None);
    assert_eq!(
        super::abort_halt_streak("three gate rejections in a row"),
        None
    );
    assert_eq!(
        super::abort_halt_streak("gate scenario floor reached"),
        None
    );
    assert_eq!(super::abort_halt_streak(""), None);
}

/// An abort-streak halt a human paused or that spent its budget stays for a
/// human, however long it has waited; one inside its cooldown does too.
#[test]
fn an_abort_halt_resumes_only_with_budget_and_after_the_cooldown() {
    let cooldown = super::auto_resume_cooldown_ms();
    let max = super::auto_resume_max();
    let now = 1_800_000_000_000_i64;
    let halted = |extra: serde_json::Value| -> Mission {
        let mut mission = json!({
            "id": 1, "gate": "/g", "accept": "gate",
            "halted": "3 gate aborts in a row", "halt_at_ms": now - cooldown,
        });
        if let Some(extra) = extra.as_object() {
            mission
                .as_object_mut()
                .expect("an object")
                .extend(extra.clone());
        }
        serde_json::from_value(mission).expect("a mission")
    };

    // (a) Inside the cooldown with no repair signal: the wait is the halt's
    // own, and no node reading can shorten it.
    let fresh = halted(json!({"halt_at_ms": now - cooldown + 1}));
    let halt_at = super::auto_resume_halt_time(&fresh, now, max, cooldown).expect("a candidate");
    assert_eq!(
        super::auto_resume_reason(&json!({"runnable_nodes": 4}), halt_at, now, cooldown),
        None
    );

    // (b) Past the cooldown with a runnable node: a blip that recovered
    // without an event still resumes, and says it was the cooldown.
    let old = halted(json!({}));
    let halt_at = super::auto_resume_halt_time(&old, now, max, cooldown).expect("a candidate");
    assert_eq!(
        super::auto_resume_reason(&json!({"runnable_nodes": 1}), halt_at, now, cooldown),
        Some(super::AutoResume::CooldownElapsed)
    );
    // Without a runnable node nothing could run: the halt stays.
    assert_eq!(
        super::auto_resume_reason(&json!({"runnable_nodes": 0}), halt_at, now, cooldown),
        None
    );
    // A repair event after the halt resumes as it did, cooldown or not.
    assert_eq!(
        super::auto_resume_reason(&json!({"source_moved": true}), halt_at, now, cooldown),
        Some(super::AutoResume::SourceMoved)
    );
    assert_eq!(
        super::auto_resume_reason(&json!({"node_recovered": true}), halt_at, now, cooldown),
        Some(super::AutoResume::NodeRecovered)
    );

    // (c) A human pause is never undone by automatic recovery.
    let paused = halted(json!({"paused": true}));
    assert_eq!(
        super::auto_resume_halt_time(&paused, now, max, cooldown),
        None
    );
    // (d) The budget spent, the halt waits for a human.
    let spent = halted(json!({"auto_resume_count": max}));
    assert_eq!(
        super::auto_resume_halt_time(&spent, now, max, cooldown),
        None
    );
    // The inter-resume cooldown also holds after an earlier auto-resume.
    let recent = halted(json!({"auto_resume_count": 1, "last_auto_resume_ms": now - 1}));
    assert_eq!(
        super::auto_resume_halt_time(&recent, now, max, cooldown),
        None
    );
    // Only the abort-streak halt is ever a candidate.
    let floor = halted(json!({"halted": "gate scenario floor reached"}));
    assert_eq!(
        super::auto_resume_halt_time(&floor, now, max, cooldown),
        None
    );
}
