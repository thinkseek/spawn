#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use super::{
    BUDGET_GAP, Mission, active_ms, budget_gap, halt_reason, merged_tree, over_budget, pinned,
    room_backoff,
};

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

#[test]
fn no_room_backs_off_doubling_to_a_cap() {
    let minutes: Vec<u64> = (0..=6)
        .map(|waits| room_backoff(waits).as_secs() / 60)
        .collect();
    assert_eq!(minutes, [0, 5, 10, 20, 40, 40, 40]);
    assert_eq!(room_backoff(u32::MAX).as_secs(), 40 * 60, "no overflow");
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
    .expect("tasks");
    assert_eq!(gated.ready().map(|task| task.id), Some(2));
    gated.accept = "gate".to_string();
    assert_eq!(gated.ready().map(|task| task.id), Some(1));
    // A report the supervisor accepted anyway is judged too, not left
    // accepted forever.
    gated.tasks.remove(0);
    assert_eq!(gated.ready().map(|task| task.id), Some(2));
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
