//! Deterministic offline tests for `spawn evolve` worktree patching and multi-island runner helpers.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use super::adversary::{extract_json_array, infer_family, parse_judge_label};
use super::pick_cross_family_red_team;
use super::worktree::{DisposableWorktree, parse_candidate_files, sanitize_rel_path};

#[test]
fn adversary_helpers_infer_family_and_parse_json_payloads() {
    assert_eq!(infer_family("deepseek-v4-1-flash-261214"), "deepseek");
    assert_eq!(infer_family("passthrough/kimi-k3-2-flash-261221"), "kimi");
    assert_eq!(
        parse_judge_label("{\"difficulty\":\"L3\",\"urgency\":\"Interactive\"}"),
        Some("l3|interactive".into())
    );
    assert_eq!(
        parse_judge_label("{\"label\":\"  PASS \"}"),
        Some("pass".into())
    );
    let arr = extract_json_array("```json\n[{\"prompt\":\"hello\"}]\n```").unwrap();
    assert_eq!(arr.len(), 1);

    let rts = vec![
        "deepseek-v4-1-flash-261214".to_string(),
        "kimi-k3-2-flash-261221".to_string(),
    ];
    assert_eq!(
        pick_cross_family_red_team(&rts, "deepseek-v4-1-flash-261214", 0),
        Some("kimi-k3-2-flash-261221")
    );
    assert_eq!(
        pick_cross_family_red_team(&rts, "deepseek-v4-1-flash-261214", 1),
        Some("deepseek-v4-1-flash-261214")
    );
    assert_eq!(
        pick_cross_family_red_team(&rts, "kimi-k3-2-flash-261221", 0),
        Some("deepseek-v4-1-flash-261214")
    );
    assert_eq!(
        pick_cross_family_red_team(&rts, "kimi-k3-2-flash-261221", 1),
        Some("kimi-k3-2-flash-261221")
    );
}

#[test]
fn sanitize_rel_path_blocks_traversal_absolute_and_git() {
    assert!(sanitize_rel_path("../etc/passwd").is_err());
    assert!(sanitize_rel_path("/etc/passwd").is_err());
    assert!(sanitize_rel_path(".git/config").is_err());
    assert_eq!(
        sanitize_rel_path("crates/spawn-core/src/grading.rs").unwrap(),
        PathBuf::from("crates/spawn-core/src/grading.rs")
    );
}

#[test]
fn parses_multi_file_and_single_target_candidate_blocks() {
    let multi = "Hypothesis: touch two files\n\
        FILE: src/a.rs\n```rust\nfn a() {}\n```\n\
        // FILE: src/b.rs\n```rust\nfn b() {}\n```\n";
    let files = parse_candidate_files(multi, None).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].0, PathBuf::from("src/a.rs"));
    assert_eq!(files[1].0, PathBuf::from("src/b.rs"));

    let single = "Hypothesis: edit target\n```rust\nfn x() -> i32 { 7 }\n```\n";
    let one = parse_candidate_files(single, Some("src/x.rs")).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].0, PathBuf::from("src/x.rs"));
    assert!(one[0].1.contains("fn x() -> i32 { 7 }"));
}

#[test]
fn disposable_worktree_applies_patch_and_cleans_up_on_drop() {
    let base = std::env::temp_dir().join(format!(
        "spawn-evolve-wt-test-{}-{}",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let repo = base.join("repo");
    let wt_root = base.join("wts");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@spawn.local"]);
    git(&["config", "user.name", "spawn-test"]);
    fs::write(repo.join("a.txt"), "orig\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "init"]);

    let wt_path;
    {
        let wt = DisposableWorktree::create(
            &repo,
            &wt_root,
            &[(PathBuf::from("a.txt"), "mutated\n".into())],
        )
        .unwrap();
        wt_path = wt.path().to_path_buf();
        assert_eq!(
            fs::read_to_string(wt_path.join("a.txt")).unwrap(),
            "mutated\n"
        );
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "orig\n");
    }
    assert!(!wt_path.exists());
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn patrol_helpers_slice_rules_and_bound_history_jsonl() {
    use super::patrol::{append_bounded_jsonl, slice_classifier_rules};

    let sample = "preamble\nconst SECURITY_STEMS: &[&str] = &[\"auth\"];\nfn classify() {}\npub const REPROBE_INTERVAL_MS: i64 = 1;\ntail\n";
    let sliced = slice_classifier_rules(sample);
    assert!(sliced.starts_with("const SECURITY_STEMS"));
    assert!(sliced.contains("fn classify()"));
    assert!(!sliced.contains("REPROBE_INTERVAL_MS"));

    let dir = std::env::temp_dir().join(format!(
        "spawn-evolve-patrol-test-{}-{}",
        std::process::id(),
        spawn_core::server_error::now_ms()
    ));
    let hist = dir.join("history.jsonl");
    for i in 1..=5 {
        append_bounded_jsonl(&hist, &format!("{{\"n\":{i}}}"), 3).unwrap();
    }
    let lines: Vec<String> = fs::read_to_string(&hist)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines, vec!["{\"n\":3}", "{\"n\":4}", "{\"n\":5}"]);
    let _ = fs::remove_dir_all(&dir);
}
