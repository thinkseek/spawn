use super::*;
use serde_json::json;
use spawn_core::coord::{LeaseMode, LeasePath, RepoPath};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn mk_landing_task(id: i64, base: &str, candidate: &str) -> Task {
    serde_json::from_value(json!({
        "id": id,
        "agent_id": format!("a{id}"),
        "session_id": format!("s{id}"),
        "brief": "task",
        "state": "landing",
        "base": base,
        "candidate": candidate,
        "revisions": 0,
        "updated_at_ms": id * 1000,
    }))
    .expect("task")
}

#[test]
fn train_depth_parses_and_clamps_bounds() {
    assert_eq!(parse_train_depth(None), DEFAULT_GATE_TRAIN_DEPTH);
    assert_eq!(parse_train_depth(Some("")), DEFAULT_GATE_TRAIN_DEPTH);
    assert_eq!(parse_train_depth(Some("bad")), DEFAULT_GATE_TRAIN_DEPTH);
    assert_eq!(parse_train_depth(Some("0")), 1);
    assert_eq!(parse_train_depth(Some("1")), 1);
    assert_eq!(parse_train_depth(Some("6")), 6);
    assert_eq!(parse_train_depth(Some("99")), MAX_GATE_TRAIN_DEPTH);
}

#[test]
fn train_slot_invariants() {
    let head = TrainSlot::Head {
        candidate: "c1".into(),
    };
    assert_eq!(head.slot(), 0);
    assert_eq!(head.candidate(), "c1");
    assert_eq!(head.root_main(), None);
    assert!(!head.is_speculative());

    let spec = TrainSlot::Speculative {
        slot: 2,
        candidate: "c3".into(),
        root_main: "m0".into(),
    };
    assert_eq!(spec.slot(), 2);
    assert_eq!(spec.candidate(), "c3");
    assert_eq!(spec.root_main(), Some("m0"));
    assert!(spec.is_speculative());
}

#[test]
fn leases_disjoint_detects_overlaps_and_allows_shared_or_disjoint() {
    let f = |p: &str, mode: LeaseMode| FileLockLease {
        path: LeasePath::File(RepoPath::new(p).unwrap()),
        mode,
    };
    let d = |p: &str, mode: LeaseMode| FileLockLease {
        path: LeasePath::Dir(RepoPath::new(p).unwrap()),
        mode,
    };
    let held = vec![
        f("src/a.ts", LeaseMode::Exclusive),
        f("src/shared.ts", LeaseMode::Shared),
    ];
    assert!(leases_disjoint(
        &held,
        &[
            f("src/b.ts", LeaseMode::Exclusive),
            f("src/shared.ts", LeaseMode::Shared),
        ]
    ));
    assert!(!leases_disjoint(
        &held,
        &[f("src/a.ts", LeaseMode::Exclusive)]
    ));
    assert!(!leases_disjoint(&held, &[d("src", LeaseMode::Exclusive)]));
    assert!(!leases_disjoint(
        &held,
        &[f("src/shared.ts", LeaseMode::Exclusive)]
    ));
}

#[test]
fn select_next_landing_and_live_main_match_exact_and_squashed_trees() {
    let tmp = std::env::temp_dir().join(format!(
        "spawn-train-test-{}-{}",
        std::process::id(),
        crate::integrate::now_ms()
    ));
    let work = tmp.join("work");
    let bare = tmp.join("source.git");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "t@t"]);
    git(&work, &["config", "user.name", "t"]);
    std::fs::write(work.join("a.txt"), "v0\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "m0"]);
    let m0 = git(&work, &["rev-parse", "HEAD"]);

    // Speculative C1 vs Graft-squashed L1 (distinct OIDs, identical tree).
    std::fs::write(work.join("a.txt"), "v1\n").unwrap();
    git(&work, &["add", "."]);
    let tree1 = git(&work, &["write-tree"]);
    let c1 = git(&work, &["commit-tree", &tree1, "-p", &m0, "-m", "spec c1"]);
    let l1 = git(
        &work,
        &["commit-tree", &tree1, "-p", &m0, "-m", "graft land l1"],
    );
    assert_ne!(c1, l1);

    // Speculative C2 on C1, C3 on C2.
    std::fs::write(work.join("b.txt"), "v2\n").unwrap();
    git(&work, &["add", "."]);
    let tree2 = git(&work, &["write-tree"]);
    let c2 = git(&work, &["commit-tree", &tree2, "-p", &c1, "-m", "spec c2"]);
    let c3 = git(&work, &["commit-tree", &tree2, "-p", &c2, "-m", "spec c3"]);

    git(&work, &["update-ref", "refs/heads/main", &m0]);
    git(&work, &["update-ref", "refs/train/c1", &c1]);
    git(&work, &["update-ref", "refs/train/l1", &l1]);
    git(&work, &["update-ref", "refs/train/c2", &c2]);
    git(&work, &["update-ref", "refs/train/c3", &c3]);
    Command::new("git")
        .args([
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    git(&bare, &["update-ref", "refs/train/c1", &c1]);
    git(&bare, &["update-ref", "refs/train/l1", &l1]);
    git(&bare, &["update-ref", "refs/train/c2", &c2]);

    let src = bare.to_str().unwrap();
    assert!(trees_equal(&bare, &c1, &l1));
    assert!(!trees_equal(&bare, &m0, &c1));
    assert!(base_matches_live_main(&bare, src, &m0));
    assert!(!base_matches_live_main(&bare, src, &c1));

    // Tasks out of train order (T2 has smaller ID than T1).
    let tasks = vec![
        mk_landing_task(10, &c1, &c2),
        mk_landing_task(20, &m0, &c1),
        mk_landing_task(30, &c2, &c3),
    ];
    let picked0 = select_next_landing(&tasks, &bare, src).unwrap();
    assert_eq!(picked0.id, 20);

    // After T1 lands on Graft as L1 (different SHA, same tree as C1):
    git(&bare, &["update-ref", "refs/heads/main", &l1]);
    assert!(base_matches_live_main(&bare, src, &c1));
    let remaining = vec![mk_landing_task(10, &c1, &c2), mk_landing_task(30, &c2, &c3)];
    let picked1 = select_next_landing(&remaining, &bare, src).unwrap();
    assert_eq!(
        picked1.id, 10,
        "must match tree-equivalent L1 == C1^{{tree}}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn resolve_active_train_supports_midflight_head_chain_and_tree_equivalent_rollover() {
    let lease = |p: &str| FileLockLease {
        path: LeasePath::File(RepoPath::new(p).unwrap()),
        mode: LeaseMode::Exclusive,
    };
    let head = RunningSlot {
        task: 101,
        base: "m0".into(),
        slot: TrainSlot::Head {
            candidate: "c1".into(),
        },
        leases: vec![lease("src/a.rs")],
    };
    // Single running Head slot admits mid-flight attachment onto its candidate tip `c1`.
    let active1 =
        resolve_active_train("m0", (4, false), std::slice::from_ref(&head), |a, b| a == b)
            .expect("active train on running Head");
    assert_eq!(active1.tip, "c1");
    assert_eq!(active1.next_slot, 1);
    assert_eq!(active1.depth_used, 1);
    assert!(active1.running_tasks.contains(&101));
    assert!(leases_disjoint(&active1.leases, &[lease("src/b.rs")]));
    assert!(!leases_disjoint(&active1.leases, &[lease("src/a.rs")]));

    // Multi-slot active chain (Head + Spec 1) accumulates both slots' leases and advances tip.
    let spec1 = RunningSlot {
        task: 102,
        base: "c1".into(),
        slot: TrainSlot::Speculative {
            slot: 1,
            candidate: "c2".into(),
            root_main: "m0".into(),
        },
        leases: vec![lease("src/b.rs")],
    };
    let active2 = resolve_active_train("m0", (4, false), &[spec1.clone(), head.clone()], |a, b| {
        a == b
    })
    .expect("active train across Head + Spec 1");
    assert_eq!(active2.tip, "c2");
    assert_eq!(active2.next_slot, 2);
    assert_eq!(active2.depth_used, 2);
    assert!(active2.running_tasks.contains(&101) && active2.running_tasks.contains(&102));
    assert!(!leases_disjoint(&active2.leases, &[lease("src/a.rs")]));
    assert!(!leases_disjoint(&active2.leases, &[lease("src/b.rs")]));
    assert!(leases_disjoint(&active2.leases, &[lease("src/c.rs")]));

    // After Head lands eagerly as tree-equivalent `l1`, live Spec 1 still supports rollover.
    let rolled = resolve_active_train("l1", (4, false), std::slice::from_ref(&spec1), |a, b| {
        a == b || (a == "c1" && b == "l1") || (a == "l1" && b == "c1")
    })
    .expect("tree-equivalent rollover after Head lands");
    assert_eq!(rolled.tip, "c2");
    assert_eq!(rolled.next_slot, 2);
    assert_eq!(rolled.depth_used, 1);
}

fn sample_running_pair() -> (RunningSlot, RunningSlot) {
    let lease = |p: &str| FileLockLease {
        path: LeasePath::File(RepoPath::new(p).unwrap()),
        mode: LeaseMode::Exclusive,
    };
    let head = RunningSlot {
        task: 101,
        base: "m0".into(),
        slot: TrainSlot::Head {
            candidate: "c1".into(),
        },
        leases: vec![lease("src/a.rs")],
    };
    let spec1 = RunningSlot {
        task: 102,
        base: "c1".into(),
        slot: TrainSlot::Speculative {
            slot: 1,
            candidate: "c2".into(),
            root_main: "m0".into(),
        },
        leases: vec![lease("src/b.rs")],
    };
    (head, spec1)
}

#[test]
fn midflight_train_rejects_shares_server_broken_chain_and_depth_cap() {
    let (head, spec1) = sample_running_pair();
    assert!(
        resolve_active_train("m0", (4, true), std::slice::from_ref(&head), |a, b| a == b).is_none(),
        "shares_server must reject attachment"
    );
    assert!(
        resolve_active_train("m0", (1, false), std::slice::from_ref(&head), |a, b| a == b)
            .is_none(),
        "depth=1 must reject attachment"
    );
    assert!(
        resolve_active_train("m0", (2, false), &[head.clone(), spec1.clone()], |a, b| {
            a == b
        })
        .is_none(),
        "at depth cap must reject attachment"
    );
    assert!(
        resolve_active_train("m0", (4, false), std::slice::from_ref(&spec1), |a, b| a
            == b)
        .is_none(),
        "orphaned Spec 1 after Head failed (main still m0) must reject attachment"
    );
    assert!(
        resolve_active_train("m_ext", (4, false), std::slice::from_ref(&head), |a, b| {
            a == b
        })
        .is_none(),
        "external main move must reject attachment"
    );
    assert!(
        resolve_active_train("m0", (4, false), &[], |a, b| a == b).is_none(),
        "empty running slots must return None"
    );
}

#[test]
fn speculative_admissible_rejects_gates_cap_duplicates_and_unseeded_base() {
    let (head, spec1) = sample_running_pair();
    let bases = HashSet::from(["c1".to_string()]);
    assert!(speculative_admissible(
        (102, "c1"),
        (false, 1, 4, 4),
        std::slice::from_ref(&head),
        &bases,
    ));
    assert!(
        !speculative_admissible(
            (102, "c1"),
            (true, 1, 4, 4),
            std::slice::from_ref(&head),
            &bases,
        ),
        "shares_server must block speculative admission"
    );
    assert!(
        !speculative_admissible(
            (102, "c1"),
            (false, 4, 4, 4),
            std::slice::from_ref(&head),
            &bases,
        ),
        "global gates cap must block speculative admission"
    );
    assert!(
        !speculative_admissible(
            (103, "c1"),
            (false, 2, 4, 2),
            &[head.clone(), spec1],
            &bases,
        ),
        "gate_train_depth cap must block speculative admission"
    );
    assert!(
        !speculative_admissible(
            (101, "c1"),
            (false, 1, 4, 4),
            std::slice::from_ref(&head),
            &bases,
        ),
        "duplicate already-running task must be rejected"
    );
    assert!(
        !speculative_admissible(
            (102, "c_unseeded"),
            (false, 1, 4, 4),
            std::slice::from_ref(&head),
            &bases,
        ),
        "unseeded base must be rejected"
    );
}
