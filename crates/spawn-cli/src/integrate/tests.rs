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
fn drain_gate_slots_merge_tree_and_backoff_contracts() {
    use super::{DEFAULT_GATES, MAX_GATES, gate_slots};

    for (raw, expected) in [
        (None, 7200),
        (Some("3"), 3),
        (Some(" 600 "), 600),
        (Some("86400"), 86_400),
    ] {
        assert_eq!(super::drain_secs(raw), Ok(expected));
    }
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
                .unwrap_err()
                .contains("SPAWN_INTEGRATE_DRAIN_SECS")
        );
    }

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

    let minutes: Vec<u64> = (0..=6).map(|w| room_backoff(w).as_secs() / 60).collect();
    assert_eq!(minutes, [0, 5, 10, 20, 40, 40, 40]);
    assert_eq!(room_backoff(u32::MAX).as_secs(), 40 * 60);
    assert_eq!(budget_gap(None), BUDGET_GAP);
    assert_eq!(budget_gap(Some(" 90 ")), std::time::Duration::from_secs(90));
    for bad in ["", "0", "-5", "1.5", "2m", "ten"] {
        assert_eq!(budget_gap(Some(bad)), BUDGET_GAP, "{bad:?}");
    }
    for (raw, expected) in [
        (None, vec![15, 60, 180]),
        (Some(""), vec![15, 60, 180]),
        (Some(" 1, 2, 3 "), vec![1, 2, 3]),
        (Some("0"), vec![0]),
        (Some("1, x, 3"), vec![15, 60, 180]),
        (Some("1,,3"), vec![15, 60, 180]),
    ] {
        assert_eq!(super::abort_backoff_sequence(raw), expected);
    }
}

#[test]
fn deadlock_and_serialization_pass_errors_are_classified_transient() {
    use super::pass_error_is_transient;

    // Exact rendering of a flattened `StoreError::Backend` from the
    // `spawn-postgres` backend mapper (see `backend`).
    assert!(pass_error_is_transient(
        "storage backend failure: deadlock detected (40P01) Process 1234 waits for \
         ShareLock on transaction 51287; blocked by process 5678."
    ));
    assert!(pass_error_is_transient(
        "storage backend failure: could not serialize access due to read/write \
         dependencies among transactions (40001) Detail: ..."
    ));
    // Other backend failures and integrator control errors are not lock races.
    assert!(!pass_error_is_transient(
        "storage backend failure: relation \"coord_contracts\" does not exist (42P01)"
    ));
    assert!(!pass_error_is_transient(
        "integrate: this integrator's connection to the database ended and another \
         integrator holds the lock now"
    ));
    assert!(!pass_error_is_transient("integrate: gate script missing"));
}

#[test]
fn pinned_gate_override_refusal_and_start_record_contracts() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = scratch("gate-pinned");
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

    std::fs::create_dir_all(tmp.join("spawn-one/rsi/scenarios")).unwrap();
    std::fs::create_dir_all(tmp.join("spawn-two/rsi/scenarios")).unwrap();
    std::os::unix::fs::symlink("spawn-one", tmp.join("spawn")).unwrap();
    let through = tmp.join("spawn/rsi/scenarios");
    let held = pinned(&through);
    assert!(held.ends_with("spawn-one/rsi/scenarios"));
    std::fs::remove_file(tmp.join("spawn")).unwrap();
    std::os::unix::fs::symlink("spawn-two", tmp.join("spawn")).unwrap();
    assert!(held.ends_with("spawn-one/rsi/scenarios"));
    assert!(pinned(&through).ends_with("spawn-two/rsi/scenarios"));
    let missing = tmp.join("missing/scenarios");
    assert_eq!(pinned(&missing), missing);

    let cwd = Path::new("/somewhere");
    let missing_gate = tmp.join("scripts/rsi/gate.sh");
    assert_eq!(
        super::gate_refusal(&missing_gate, false, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} does not exist (SPAWN_GATE is unset: its default \
                 scripts/rsi/gate.sh is read from the working directory /somewhere); this \
                 integrator does not start",
                missing_gate.display()
            )
            .as_str()
        )
    );
    assert_eq!(
        super::gate_refusal(&missing_gate, true, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} does not exist (from SPAWN_GATE); this integrator does not start",
                missing_gate.display()
            )
            .as_str()
        )
    );
    assert_eq!(
        super::gate_refusal(&tmp, true, cwd).as_deref(),
        Some(
            format!(
                "integrate: the gate script {} is not a readable file (from SPAWN_GATE); this integrator does not start",
                tmp.display()
            )
            .as_str()
        )
    );
    assert_eq!(super::gate_refusal(&override_gate, true, cwd), None);
    std::fs::set_permissions(&override_gate, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&override_gate).is_err() {
        assert!(
            super::gate_refusal(&override_gate, true, cwd)
                .is_some_and(|r| r.contains("is not a readable file (from SPAWN_GATE)"))
        );
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn started_record_proc_ancestors_contract() {
    let tmp = scratch("gate-started");
    let proc_dir = tmp.join("fake-proc");
    for (pid, comm, parent) in [
        (1u32, "systemd", 0u32),
        (40, "sshd", 1),
        (50, "st) 1 (234", 40),
        (60, "spawn", 50),
    ] {
        let p = proc_dir.join(pid.to_string());
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
        std::fs::write(
            p.join("stat"),
            format!("{pid} ({comm}) S {parent} {pid} {pid} 0 -1 4194560 100 0 0 0\n"),
        )
        .unwrap();
    }
    std::fs::write(
        proc_dir.join("60/cgroup"),
        "12:pids:/user.slice\n0::/user.slice/spawn-integrate.service\n",
    )
    .unwrap();
    let record = super::started_record(
        &proc_dir,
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
            "type": "integrator.started",
            "pid": 60,
            "ppid": 50,
            "parent_comm": "st) 1 (234",
            "ancestors": [
                {"pid": 50, "comm": "st) 1 (234"},
                {"pid": 40, "comm": "sshd"},
                {"pid": 1, "comm": "systemd"}
            ],
            "cwd": "/w",
            "cgroup": "/user.slice/spawn-integrate.service",
            "gate": "/w/scripts/rsi/gate.sh",
            "gate_from_env": true,
            "root": "/w/ws",
            "once": true,
        })
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[derive(Default)]
struct TestBorderLedger(spawn_host::InMemoryRefLedger);

impl spawn_host::RefLedger for TestBorderLedger {
    spawn_host::delegate_ref_ledger!(
        0;
        record_snapshot, get_snapshot, get_snapshot_by_oid, cas_ref, list_refs, list_projects
    );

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
fn mission_halt_ready_parked_and_acceptance_evidence_contracts() {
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

    let mut parked = mission(0, 0, 0);
    parked.accept = "gate".to_string();
    parked.tasks = serde_json::from_value(json!([
        {
            "id": 1,
            "agent_id": "agent_a",
            "session_id": "session_a",
            "state": "reported",
            "gate_parked_pushed": "a1",
            "gate_load_sensitive_pushed": "a1",
            "gate_load_sensitive_scenarios": ["099.sh", "046.sh"]
        },
        {
            "id": 2,
            "agent_id": "agent_b",
            "session_id": "session_b",
            "state": "reported",
            "gate_load_sensitive_scenarios": null
        },
    ]))
    .unwrap();
    assert_eq!(parked.ready().map(|t| t.id), Some(2));
    assert_eq!(parked.parked().map(|t| t.id).collect::<Vec<_>>(), [1]);
    parked.tasks.remove(1);
    assert_eq!(parked.ready().map(|t| t.id), None);
}

#[test]
fn gate_acceptance_evidence_and_verifier_digest_contracts() {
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
        "verdict": "accepted",
        "passed": ["check-tests.sh", "040.sh"],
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
        json!({
            "verdict": "accepted",
            "passed": ["check-tests.sh"],
            "reused": ["040.sh"],
            "verified_tests": ["coord::tests::chain::valid_leaf"]
        }),
        json!({
            "verdict": "accepted",
            "passed": ["check-tests.sh", "040.sh"],
            "quarantined": ["040.sh"],
            "verified_tests": ["coord::tests::chain::valid_leaf"]
        }),
        json!({"verdict": "accepted", "passed": ["check-tests.sh", "040.sh"]}),
        json!({
            "verdict": "accepted",
            "probe": true,
            "passed": ["check-tests.sh", "040.sh"],
            "verified_tests": ["coord::tests::chain::valid_leaf"]
        }),
    ] {
        assert!(super::verify_gate_acceptance_evidence(&acceptance, &bad).is_err());
    }
    let rev = NonEmpty::new(vec![Acceptance::Review {}]).unwrap();
    assert!(super::verify_gate_acceptance_evidence(&rev, &good).is_err());
    super::verify_gate_acceptance_evidence_with_review(&rev, &good, true).unwrap();
    assert!(
        super::resolve_gate_verifier_digest(
            &json!({
                "base": "abc"
            }),
            &good["env"],
        )
        .is_err()
    );
    assert!(super::resolve_gate_verifier_digest(&good["inputs"], &json!({})).is_err());
}

#[test]
fn gate_acceptance_evidence_verifies_cargo_test_target_and_filter_tokens() {
    use spawn_core::coord::{Acceptance, NonEmpty, Text};

    let cargo_verdict = json!({
        "verdict": "accepted",
        "passed": ["check-tests.sh"],
        "verified_tests": [
            "cargo-target::spawn-cli::test::verify_chain",
            "cargo-target::spawn-cli::test::help",
            "cargo-target::spawn-cli::bin::spawn",
            "cargo-target::spawn-core::lib::spawn_core",
            "cargo-target::spawn-core::doc::spawn_core",
            "verify_chain_cli_receipt_negative_tamper_size_and_anchor_contracts",
            "serve::approvals::tests::approves",
            "serve::stream::tests::streams",
            "transcripts::parses_line",
        ]
    });
    for ok_cmd in [
        "cargo test -p spawn-cli --test verify_chain",
        "cargo test --package=spawn-cli --test=verify_chain",
        "cargo test -p spawn-core",
        "cargo test -p spawn-core --doc",
        "cargo test -p spawn-core --lib transcripts",
        "cargo test -p spawn-cli --test verify_chain --test help",
        "cargo test -p spawn-cli --bin=spawn serve::approvals::tests",
        "cargo test -p spawn-cli serve::approvals::tests && cargo test -p spawn-cli serve::stream::tests",
    ] {
        let acc = NonEmpty::new(vec![Acceptance::Test {
            name: Text::new(ok_cmd).unwrap(),
        }])
        .unwrap();
        super::verify_gate_acceptance_evidence(&acc, &cargo_verdict)
            .unwrap_or_else(|e| panic!("expected {ok_cmd:?} to verify, got {e}"));
    }
    for bad_cmd in [
        "cargo test -p spawn-cli --test missing_test",
        "cargo test -p spawn-cli --test=definitely_missing_target",
        "cargo test -p spawn-cli --bin=definitely_missing_bin",
        "cargo test -p spawn-cli --test",
        "cargo test -p spawn-cli --bin",
        "cargo test -p",
        "cargo test -p spawn-cli --test=",
        "cargo test -p spawn-cli --doc",
        "cargo test -p spawn-postgres",
        "cargo test -p spawn-cli --bin spawn -- nonexistent_filter",
        "cargo test -p spawn-cli --test verify_chain && node --test web/test/alerts.test.ts",
        "cargo-target::spawn-cli::test::verify_chain",
    ] {
        let acc = NonEmpty::new(vec![Acceptance::Test {
            name: Text::new(bad_cmd).unwrap(),
        }])
        .unwrap();
        assert!(
            super::verify_gate_acceptance_evidence(&acc, &cargo_verdict).is_err(),
            "expected {bad_cmd:?} to fail closed"
        );
    }
}

#[test]
fn gate_evidence_gap_classifier_names_each_missing_evidence_shape() {
    let shapes = [
        "gate verdict lacks verified test evidence for Test(cargo test -p spawn-cli --test verify_chain)",
        "gate verdict lacks passed check evidence for Check(check-tests)",
        "gate verdict lacks executed Scenario(040) evidence",
    ];
    for error in shapes {
        assert!(
            super::is_gate_evidence_gap_error(error),
            "expected evidence-gap classification for {error}"
        );
    }
    for other in [
        "cannot sign gate attestation unless verdict is accepted",
        "the gate timed out",
        "host fault on check-tests.sh: no room",
        "task 1778: patch is larger than 100000 bytes",
    ] {
        assert!(
            !super::is_gate_evidence_gap_error(other),
            "must not classify {other:?} as an evidence gap"
        );
    }
}

#[test]
fn gate_evidence_gap_fault_is_named_non_counting_and_keeps_gate_evidence() {
    let accepted = json!({
        "type": "task.gated", "id": 1778, "verdict": "accepted",
        "revision": 3, "base": "68dca287bcc09bf1cdc2219c13cc6250cc8b72f1",
        "candidate": "85aee4470c650301a3b3470817304111ce70bd98",
        "passed": ["check-tests.sh", "040.sh", "check-web.sh"],
        "verified_tests": ["cargo-target::spawn-cli::test::help"],
        "attestation_signature": "should-be-dropped",
    });
    let error = "gate verdict lacks verified test evidence for Test(cargo test -p spawn-cli --test verify_chain)";
    let fault = super::gate_evidence_gap_fault(
        1778,
        3,
        "68dca287bcc09bf1cdc2219c13cc6250cc8b72f1",
        &accepted,
        error,
        std::time::Duration::from_mins(5),
    );
    assert_eq!(fault["verdict"], "host_fault");
    assert_eq!(fault["evidence"], super::GATE_EVIDENCE_GAP);
    assert_eq!(fault["missing_evidence"], error);
    assert_eq!(fault["evidence_gap"], true);
    assert_eq!(fault["escalate"], false);
    assert_eq!(fault["backoff_ms"], 300_000);
    assert!(
        fault["reason"]
            .as_str()
            .unwrap()
            .contains("cargo test -p spawn-cli --test verify_chain")
    );
    // The gate's actual evidence stays attached for diagnosis.
    assert_eq!(fault["passed"], accepted["passed"]);
    assert_eq!(
        fault["verified_tests"],
        json!(["cargo-target::spawn-cli::test::help"])
    );
    // No half-signed attestation may ride along on a fault record.
    assert!(fault.get("attestation_signature").is_none());
}

#[test]
fn gate_built_verdict_round_trips_through_integrator_evidence_check() {
    use spawn_core::coord::{Acceptance, NonEmpty, Text};
    use std::os::unix::process::ExitStatusExt;

    // Exactly the shape `scripts/rsi/gate.sh` emits on an accepted gate:
    // VERIFIED_TESTS lines from check-tests.sh followed by the single-line
    // verdict fact (`verdict_raw`), which itself carries only scenario names.
    let verdict_raw = r#"{"v":1,"verdict":"accepted","passed":["check-tests.sh","040.sh","check-web.sh"],"base":"68dca287bcc09bf1cdc2219c13cc6250cc8b72f1","candidate":"85aee4470c650301a3b3470817304111ce70bd98"}"#;
    let stdout = format!(
        "| == check-tests\nVERIFIED_TESTS cargo-target::spawn-cli::test::verify_chain \
         verify_chain_cli_receipt_negative_tamper_size_and_anchor_contracts\n{verdict_raw}\n"
    );
    let run = crate::gate::Run {
        status: std::process::ExitStatus::from_raw(0),
        stdout,
        stderr: String::new(),
    };
    let verdict = crate::gate::decide(&run, Some(verdict_raw)).expect("gate verdict parses");
    assert!(verdict.accepted);
    assert!(
        verdict
            .verified_tests
            .contains(&"cargo-target::spawn-cli::test::verify_chain".to_string())
    );

    // Mirror VerdictSink::record_verdict_fields: the parsed evidence is what
    // reaches the attested record.
    let mut record = json!({
        "verdict": "accepted",
        "passed": verdict.passed,
    });
    if !verdict.verified_tests.is_empty() {
        record["verified_tests"] = json!(verdict.verified_tests);
    }
    let acceptance = NonEmpty::new(vec![Acceptance::Test {
        name: Text::new("cargo test -p spawn-cli --test verify_chain").unwrap(),
    }])
    .unwrap();
    super::verify_gate_acceptance_evidence(&acceptance, &record)
        .expect("a verdict built by the gate must satisfy the integrator evidence check");

    // The incident shape: the same accepted verdict with NO per-test evidence
    // (old gate/check-tests) is refused once, naming the exact missing entry.
    let bare_stdout = format!("| == check-tests\n{verdict_raw}\n");
    let bare_run = crate::gate::Run {
        status: std::process::ExitStatus::from_raw(0),
        stdout: bare_stdout,
        stderr: String::new(),
    };
    let bare = crate::gate::decide(&bare_run, Some(verdict_raw)).expect("bare verdict parses");
    assert!(bare.verified_tests.is_empty());
    let bare_record = json!({"verdict": "accepted", "passed": bare.passed});
    let err = super::verify_gate_acceptance_evidence(&acceptance, &bare_record)
        .expect_err("a verdict without test evidence must fail closed");
    assert!(
        err.contains("gate verdict lacks verified test evidence for Test(cargo test -p spawn-cli --test verify_chain)"),
        "unexpected actionable error: {err}"
    );
}

#[test]
fn gate_acceptance_evidence_verifies_a_new_scalar_test_entry() {
    use spawn_core::coord::{Acceptance, NonEmpty, Text};

    // A brand-new scalar `#[test]` entry (not a cargo clause) is verified by
    // the exact-token / namespace-prefix rule against the names check-tests
    // prints.
    let record = json!({
        "verdict": "accepted",
        "passed": ["check-tests.sh"],
        "verified_tests": [
            "verify_chain::tests::new_scalar_anchor_contract",
            "other_crate::tests::unrelated"
        ]
    });
    let acc = NonEmpty::new(vec![Acceptance::Test {
        name: Text::new("verify_chain::tests::new_scalar_anchor_contract").unwrap(),
    }])
    .unwrap();
    super::verify_gate_acceptance_evidence(&acc, &record).unwrap();

    let prefix_acc = NonEmpty::new(vec![Acceptance::Test {
        name: Text::new("verify_chain::tests").unwrap(),
    }])
    .unwrap();
    super::verify_gate_acceptance_evidence(&prefix_acc, &record).unwrap();

    let missing = NonEmpty::new(vec![Acceptance::Test {
        name: Text::new("verify_chain::tests::does_not_exist").unwrap(),
    }])
    .unwrap();
    assert!(super::verify_gate_acceptance_evidence(&missing, &record).is_err());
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
fn integrate_d6_ledger_outage_fails_closed_instead_of_falling_back_to_git() {
    use spawn_cas::{Digest, GitOid};
    use spawn_host::{
        CasMerkleStore, D6RefKind, D6StoreError, DynRefLedger, LedgerRef, LedgerSnapshot,
        LocalWorkspaceStore, RefLedger, workspace::D6StoreOptions,
    };

    struct FaultyRefLedger;
    fn outage<T>() -> Result<T, D6StoreError> {
        Err(D6StoreError::Ledger("injected ledger outage".to_string()))
    }
    impl RefLedger for FaultyRefLedger {
        fn record_snapshot(
            &self,
            _: &Digest,
            _: &GitOid,
            _: &Digest,
            _: &[Digest],
            _: &str,
            _: i64,
        ) -> Result<Digest, D6StoreError> {
            outage()
        }
        fn get_snapshot(&self, _: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            outage()
        }
        fn get_snapshot_by_oid(&self, _: &GitOid) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            outage()
        }
        fn cas_ref(
            &self,
            _: &str,
            _: &str,
            _: D6RefKind,
            _: Option<&Digest>,
            _: &Digest,
            _: &str,
        ) -> Result<u64, D6StoreError> {
            outage()
        }
        fn land_main_ref(
            &self,
            _: &str,
            _: &str,
            _: Option<&Digest>,
            _: &Digest,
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
fn copy_tree_keeps_modes_and_symlinks_and_chmod_never_follows_them() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
    let set =
        |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    let root = scratch("copy-tree");
    let (src, dst, outside) = (root.join("src"), root.join("dst"), root.join("outside"));
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("sub/run.sh"), "").unwrap();
    std::fs::write(&outside, "x").unwrap();
    std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();
    for (path, m) in [
        (src.join("sub/run.sh"), 0o500),
        (outside.clone(), 0o400),
        (src.join("sub"), 0o555),
    ] {
        set(&path, m);
    }
    super::copy_tree(&src, &dst).unwrap();
    assert_eq!(std::fs::read_link(dst.join("link")).unwrap(), outside);
    assert_eq!(
        (mode(&dst.join("sub")), mode(&dst.join("sub/run.sh"))),
        (0o555, 0o500)
    );
    super::chmod_u_rwx(&dst);
    assert_eq!(
        (mode(&dst.join("sub")), mode(&dst.join("sub/run.sh"))),
        (0o755, 0o700)
    );
    assert_eq!(
        mode(&outside),
        0o400,
        "a symlink's target is never chmodded"
    );
    super::chmod_u_rwx(&src);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn gate_event_is_quality_checks_note_alongside_reason() {
    for (reason, note, expected) in [
        ("gate failed", "verify_chain refused: bad digest", false),
        ("", "base does not build", false),
        ("tests failed", "assertion mismatch in handler", true),
    ] {
        let ev = json!({ "verdict": "rejected", "reason": reason, "note": note });
        assert_eq!(super::gate_event_is_quality(&ev), expected, "{ev}");
    }
}

#[test]
fn push_lease_refuses_local_target_executable_hooks() {
    use std::os::unix::fs::PermissionsExt;

    let root = scratch("push-lease-hooks");
    let target = root.join("target.git");
    git(&["init", "-q", "--bare", target.to_str().unwrap()]).expect("bare target");
    let marker = root.join("hook-ran");
    let hook = target.join("hooks").join("pre-receive");
    std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).expect("hook");
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let err = super::push_lease(
        root.join("mirror.git").to_str().unwrap(),
        target.to_str().unwrap(),
        "main",
        "0000000000000000000000000000000000000000",
        "1111111111111111111111111111111111111111",
    )
    .expect_err("push_lease must refuse executable target hooks");
    assert!(err.contains("executable hook"), "{err}");
    assert!(!marker.exists(), "pre-receive hook must not run");
    let _ = std::fs::remove_dir_all(&root);
}
